//! `fjo webhook` — webhooks at repository, organization, user, and **global** scope.
//!
//! `gh` has no `webhook` command at all, and `tea` has none either, so this group has no
//! muscle memory to copy; it copies the *shape* of `gh`'s other groups instead —
//! `list/create/view/edit/delete` — and adds `test`.
//!
//! # Four scopes, one command
//!
//! Forgejo hangs webhooks off four different collections:
//!
//! ```text
//! /repos/{owner}/{repo}/hooks   default; the repository from -R or the checkout
//! /orgs/{org}/hooks             --org NAME
//! /user/hooks                   --user   (the authenticated user's own hooks)
//! /admin/hooks                  --global (instance-wide; needs an admin token)
//! ```
//!
//! Making that a flag rather than four command groups is the whole reason this is porcelain:
//! the four collections have identical payloads, identical verbs, and identical human output,
//! and a user who has learned `fjo webhook list` knows all four.
//!
//! # Config is an untyped object
//!
//! The API models a hook's configuration as a free-form map, so the *server* is the validator
//! and this command deliberately does not second-guess it: `-f key=value` reaches the map
//! verbatim. `--url` and `--content-type` are sugar for the two keys every hook needs, because
//! `-f url=…` for a mandatory field is a trap the first time someone forgets it and gets a hook
//! that posts nowhere.
//!
//! # `--inactive`, not `--active`
//!
//! `CreateHookOption.active` defaults to `false`, which means a hook created with the API's own
//! default delivers nothing and looks fine in the UI. This command defaults it to **true** and
//! spells the other direction `--inactive`, because "created a webhook that silently drops every
//! event" is not a default worth being faithful to.
//!
//! # Events
//!
//! The names a hook is read with are not the names it is written with. `issues` and
//! `pull_request` in a request switch on their whole group, while in an answer each stands for
//! that one event; a review's three events are answered by names no request may use. So an edit
//! works on the events as they are read ([`reads_back`]) and writes each by its narrow name
//! ([`sent_as`]): sending back what was read would switch on every pull request event of a hook
//! that had one.
//!
//! Forgejo drops a name it does not know without a word, and its edit never touches `package`,
//! `action_run_*`, `workflow_run_*` and `workflow_job_*` (`editHook`,
//! `routers/api/v1/utils/hook.go`). The answer is therefore compared with what was asked for,
//! and a difference is an error ([`check_applied`]).
//!
//! # A webhook set to "All events" loses that setting with any edit
//!
//! The web page can set a hook to be sent everything. The API has no word for it: such a hook reads
//! back with every event, and `editHook` always turns the setting off and picks from the names it
//! can change, whatever the edit was for. The events above then stop, for good, since no edit can
//! switch one on. So `edit` refuses a hook that reads back with every event ([`sent_everything`])
//! unless `--unset-all-events` says to go on, and says afterwards which events it switched off.
//!
//! # `edit` cannot change the signing secret
//!
//! Forgejo reads a hook's secret only when the hook is created. `editHook` reads `url`,
//! `content_type` and Slack's four keys from the config and nothing else, so a `secret` in an
//! edit is dropped without a word. `edit` therefore refuses `--secret-file` and `-f secret=…`
//! before any request; the way to a new secret is to delete the hook and create it again.
//!
//! # What a hook holds that is a credential
//!
//! A receiver's URL often is its credential: Slack's `/services/T…/B…/<token>`, a `?token=`
//! query, a `user:password@` prefix. The human views (`list`, `view`, and what `create` and
//! `edit` print) mask it by where it delivers, not by the hook's type, with the rule that masks
//! request bodies: a URL on another host than the instance shows only `scheme://host/<redacted>`,
//! and one on the instance itself drops its userinfo and shows a query as `?…`.
//! `view --reveal-url` shows it whole.
//!
//! Forgejo also answers with the Authorization header decrypted, and with a Telegram hook's bot
//! token in `metadata`. The human views say that a header is set and mask the token. `--json` is
//! the API's document, and holds all three as the server sent them.

use std::collections::{BTreeMap, BTreeSet};

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::forgejo_model::{CreateHookOption, CreateHookOptionType, EditHookOption, Hook};
use forgejo_client::{Api, query};
use forgejo_core::error::Result;
use forgejo_core::error::render::Command;
use forgejo_core::http::redact;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::HookId;

use crate::args::{HookContentType, OwnerScope, YesArg, open_enum};
use crate::cmd::support::interact::{self, Ask, InDryRun, Needed, SecretAsk, SecretSource};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::value_file;
use crate::cmd::support::{self, Compare, Emit, FieldTable, FileArg, Prepared, SetEdit, Shape};
use crate::global::GlobalOpts;
use crate::output::Table;
use crate::runtime::Runtime;

/// Every hook payload — repository, org, user, global — is the same `Hook`, so one field table
/// serves all four scopes and `--json` means the same thing everywhere.
const OP_LIST: &str = "repoListHooks";
const OP_ONE: &str = "repoGetHook";

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List webhooks
    List(CommonArgs),
    /// Create a webhook
    Create(CreateArgs),
    /// Show one webhook, with its whole configuration
    View(OneArgs),
    /// Change a webhook, leaving everything you did not name alone
    Edit(EditArgs),
    /// Delete a webhook
    Delete(DeleteArgs),
    /// Ask the server to deliver a synthetic push event (repository scope only)
    Test(TestArgs),
}

/// Which of the four collections to act on.
///
/// `--repo` is not declared here: it is the global `-R/--repo`, and the repository scope is what
/// you get when none of these is given.
#[derive(Debug, Clone, ClapArgs)]
pub struct ScopeArgs {
    /// Act on an organization's webhooks
    #[arg(long, value_name = "NAME", value_parser = crate::args::account_name, conflicts_with_all = ["user", "global"])]
    pub org: Option<String>,

    /// Act on your own account's webhooks
    #[arg(long, conflicts_with_all = ["org", "global"])]
    pub user: bool,

    /// Act on the instance's global webhooks (needs an admin token)
    #[arg(long, conflicts_with_all = ["org", "user"])]
    pub global: bool,
}

#[derive(Debug, ClapArgs)]
pub struct CommonArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct OneArgs {
    /// The webhook's numeric id, as shown by `fjo webhook list`
    #[arg(value_parser = crate::args::refusing::<HookId>, value_name = "ID")]
    pub id: HookId,
    /// Show the delivery URL whole instead of redacted
    #[arg(long = "reveal-url")]
    pub reveal_url: bool,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[arg(value_parser = crate::args::refusing::<HookId>, value_name = "ID")]
    pub id: HookId,
    #[command(flatten)]
    pub scope: ScopeArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct TestArgs {
    #[arg(value_parser = crate::args::refusing::<HookId>, value_name = "ID")]
    pub id: HookId,
    /// Pretend the push was to this ref
    #[arg(long, value_name = "REF", value_parser = crate::args::ref_name)]
    pub r#ref: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Where to POST the payload
    #[arg(long, value_name = "URL")]
    pub url: String,

    /// Delivery format. The spec lists forgejo, gitea, gogs, slack, discord, dingtalk,
    /// telegram, msteams, feishu, wechatwork, matrix, packagist and sourcehut_builds; an unlisted
    /// value is sent verbatim, so a newer instance's type still works.
    #[arg(long = "type", value_name = "TYPE", default_value = "forgejo", value_parser = open_enum::<CreateHookOptionType>(), hide_possible_values = true)]
    pub kind: CreateHookOptionType,

    /// Events to deliver; repeatable. Defaults to `push`. `issues` and `pull_request` stand for
    /// every event of their kind, `issues_only` and `pull_request_only` for the bare one.
    #[arg(short = 'e', long = "event", value_name = "EVENT")]
    pub event: Vec<String>,

    /// Payload encoding: json or form
    #[arg(long, value_name = "TYPE", default_value = "json", value_parser = open_enum::<HookContentType>(), hide_possible_values = true)]
    pub content_type: HookContentType,

    /// Only deliver pushes whose branch matches this glob
    #[arg(long, value_name = "GLOB")]
    pub branch_filter: Option<String>,

    /// Value for the Authorization header the server will send
    #[arg(long, value_name = "HEADER")]
    pub authorization_header: Option<String>,

    /// Read the Authorization header value from a file; '-' reads stdin
    #[arg(
        long = "authorization-header-file",
        value_name = "FILE",
        conflicts_with = "authorization_header"
    )]
    pub authorization_header_file: Option<FileArg>,

    /// Read the signing secret from a file; '-' reads stdin
    #[arg(long = "secret-file", value_name = "FILE")]
    pub secret_file: Option<FileArg>,

    /// Any other configuration key: -f channel=#ci. Repeatable, and passed through unvalidated
    /// because the API models the config as an untyped object.
    #[arg(short = 'f', long = "field", value_name = "KEY=VALUE")]
    pub field: Vec<String>,

    /// Create the hook switched off
    #[arg(long)]
    pub inactive: bool,

    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[arg(value_parser = crate::args::refusing::<HookId>, value_name = "ID")]
    pub id: HookId,

    /// Where to POST the payload
    #[arg(long, value_name = "URL")]
    pub url: Option<String>,

    /// Payload encoding: json or form
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<HookContentType>(), hide_possible_values = true)]
    pub content_type: Option<HookContentType>,

    /// Add an event to the set; repeatable. `issues` and `pull_request` stand for every event of
    /// their kind, `issues_only` and `pull_request_only` for the bare one.
    #[arg(long = "add-event", value_name = "EVENT")]
    pub add_event: Vec<String>,

    /// Remove an event from the set; repeatable, with the same names as --add-event
    #[arg(long = "remove-event", value_name = "EVENT")]
    pub remove_event: Vec<String>,

    /// Only deliver pushes whose branch matches this glob
    #[arg(long, value_name = "GLOB")]
    pub branch_filter: Option<String>,

    /// Value for the Authorization header the server will send
    #[arg(long, value_name = "HEADER")]
    pub authorization_header: Option<String>,

    /// Read the Authorization header value from a file; '-' reads stdin
    #[arg(
        long = "authorization-header-file",
        value_name = "FILE",
        conflicts_with = "authorization_header"
    )]
    pub authorization_header_file: Option<FileArg>,

    /// Refused: Forgejo cannot change a hook's signing secret. Accepted only to say so
    #[arg(long = "secret-file", value_name = "FILE", hide = true)]
    pub secret_file: Option<FileArg>,

    /// Set a configuration key; repeatable
    #[arg(short = 'f', long = "field", value_name = "KEY=VALUE")]
    pub field: Vec<String>,

    /// Edit a webhook that reads back with every event. If it is set to all events, the edit ends
    /// that, and with it the events the API cannot switch on again: package, workflow runs and jobs
    #[arg(long = "unset-all-events")]
    pub unset_all_events: bool,

    /// Switch the hook on
    #[arg(long, conflicts_with = "inactive")]
    pub active: bool,

    /// Switch the hook off
    #[arg(long)]
    pub inactive: bool,

    #[command(flatten)]
    pub scope: ScopeArgs,
}

impl ScopeArgs {
    /// The collection the flags name. Only the repository scope needs `git`, so `--global` works
    /// outside a checkout.
    fn resolve(&self, rt: &Runtime, globals: &GlobalOpts) -> Result<OwnerScope> {
        OwnerScope::from_flags(self.org.as_deref(), self.user, self.global, || {
            Ok(rt.repo(globals)?.slug.clone())
        })
    }

    /// `fjo <words>` on the collection these flags name, for a refusal made before any request:
    /// `--org NAME`, `--user` or `--global`, or the repository typed with `-R`.
    fn again(&self, words: &str, globals: &GlobalOpts) -> Command {
        let reach = support::Reach::of(globals);
        match (&self.org, self.user, self.global) {
            (Some(org), _, _) => reach.command(words).flag_value("--org", org),
            (None, true, _) => reach.command(words).flag("--user"),
            (None, false, true) => reach.command(words).flag("--global"),
            (None, false, false) => reach.typed(words),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::List(_) => FieldTable::Op(OP_LIST),
        Cmd::View(_) | Cmd::Create(_) | Cmd::Edit(_) => FieldTable::Op(OP_ONE),
        // `delete` and `test` answer 204, so there is nothing to select.
        Cmd::Delete(_) | Cmd::Test(_) => FieldTable::REPORTS,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, table)? else { return Ok(()) };

    // Parsed before the runtime exists, so `-f nonsense` or a contradictory `--add-event` /
    // `--remove-event` pair is a usage error rather than "no Forgejo host is set up yet". The
    // secret and header files are read here too, so a missing file or a second `-` stops the
    // command before any credential is looked up; a dry run reads neither (see `secret_file`).
    let (config, header) = match &args.command {
        Cmd::Create(a) => {
            let config = create_config(a)?;
            (config, header(a.authorization_header.as_ref(), a.authorization_header_file.as_ref())?)
        }
        Cmd::Edit(a) => {
            // Forgejo reads event names ignoring case.
            let (add, remove) = (lowercase(&a.add_event), lowercase(&a.remove_event));
            SetEdit::new(&add, &remove).validate("event", Compare::Exact)?;
            let config = config_from(&a.field)?;
            refuse_secret_on_edit(&config, a.secret_file.as_ref(), |words| {
                a.scope.again(words, globals)
            })?;
            (config, header(a.authorization_header.as_ref(), a.authorization_header_file.as_ref())?)
        }
        Cmd::List(_) | Cmd::View(_) | Cmd::Delete(_) | Cmd::Test(_) => (BTreeMap::new(), None),
    };

    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);

        match &args.command {
            Cmd::List(a) => {
                let target = a.scope.resolve(rt, globals)?;
                list(&api, &target, globals, emit).await
            }
            Cmd::View(a) => {
                let target = a.scope.resolve(rt, globals)?;
                let hook = get(&api, &target, a.id).await?;
                let url = if a.reveal_url { Url::Whole } else { Url::Redacted };
                emit.one(&hook, |t| detail(t, &hook, url, instance_of(&api)))
            }
            Cmd::Create(a) => {
                let target = a.scope.resolve(rt, globals)?;
                history_notes(rt.term(), a.authorization_header.is_some(), &a.field);
                create(&api, &target, a, config, header, emit).await
            }
            Cmd::Edit(a) => {
                let target = a.scope.resolve(rt, globals)?;
                history_notes(rt.term(), a.authorization_header.is_some(), &a.field);
                edit(&api, &target, a, config, header, emit).await
            }
            Cmd::Delete(a) => {
                let target = a.scope.resolve(rt, globals)?;
                // An id is acted on as typed: the delete is what finds a missing one.
                let plan = Plan::resolve(&[a.id], async |id: &HookId| Ok(*id), |id| *id).await?;
                plan.confirm(a.yes, |id| format!("delete webhook {id} on {target}"))?;
                plan.run(async |id| {
                    delete(&api, &target, id).await?;
                    emit.done(&format!("deleted webhook {id}"));
                    Ok(())
                })
                .await
            }
            Cmd::Test(a) => {
                let slug = &rt.repo(globals)?.slug;
                let query = match &a.r#ref {
                    Some(r) => forgejo_client::query::RepoTestHookQuery::default().with_ref(r),
                    None => forgejo_client::query::RepoTestHookQuery::default(),
                };
                api.repo().test_hook(&slug.owner, &slug.name, a.id.get(), &query).await?;
                emit.done(&format!(
                    "requested a test push delivery from {} to webhook {}",
                    slug, a.id
                ));
                Ok(())
            }
        }
    })
}

// --------------------------------------------------------------------------------- the calls

async fn list(api: &Api, target: &OwnerScope, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    let window = support::Window::new(globals);
    let hooks = match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            let (q, ops) = (query::RepoListHooksQuery::default(), api.repo());
            let probe = |p| ops.list_hooks_page(owner, name, &q, p);
            support::fetch(globals, window, ops.list_hooks(owner, name, &q), probe).await?
        }
        OwnerScope::Org(org) => {
            let (q, ops) = (query::OrgListHooksQuery::default(), api.org());
            let probe = |p| ops.list_hooks_page(org, &q, p);
            support::fetch(globals, window, ops.list_hooks(org, &q), probe).await?
        }
        OwnerScope::Me => {
            let (q, ops) = (query::UserListHooksQuery::default(), api.user());
            let probe = |p| ops.list_hooks_page(&q, p);
            support::fetch(globals, window, ops.list_hooks(&q), probe).await?
        }
        OwnerScope::Global => {
            let (q, ops) = (query::AdminListHooksQuery::default(), api.admin());
            let probe = |p| ops.list_hooks_page(&q, p);
            support::fetch(globals, window, ops.list_hooks(&q), probe).await?
        }
    };

    let shown = hooks.counted("webhooks");
    let hooks = hooks.items;
    let instance = instance_of(api);
    emit.list(&hooks, shown, |table| {
        table.headers(["ID", "TYPE", "URL", "EVENTS", "ACTIVE"]);
        for h in &hooks {
            table.row([
                h.id.to_string(),
                h.r#type.clone(),
                redacted_url(&h.url, instance),
                h.events.join(","),
                if h.active { "active" } else { "inactive" }.to_owned(),
            ]);
        }
    })
}

/// `fjo webhook view ID` on the collection `target`.
fn view_command(target: &OwnerScope, id: impl std::fmt::Display) -> Command {
    let view = support::command("webhook view").operand(&id.to_string());
    match target {
        OwnerScope::Repo(slug) => view.with_repo(slug),
        OwnerScope::Org(org) => view.flag_value("--org", org),
        OwnerScope::Me => view.flag("--user"),
        OwnerScope::Global => view.flag("--global"),
    }
}

async fn get(api: &Api, target: &OwnerScope, id: HookId) -> Result<Hook> {
    match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            api.repo().get_hook(owner, name, id.get()).await
        }
        OwnerScope::Org(org) => api.org().get_hook(org, id.get()).await,
        OwnerScope::Me => api.user().get_hook(id.get()).await,
        OwnerScope::Global => api.admin().get_hook(id.get()).await,
    }
}

async fn delete(api: &Api, target: &OwnerScope, id: HookId) -> Result<()> {
    match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            api.repo().delete_hook(owner, name, id.get()).await
        }
        OwnerScope::Org(org) => api.org().delete_hook(org, id.get()).await,
        OwnerScope::Me => api.user().delete_hook(id.get()).await,
        OwnerScope::Global => api.admin().delete_hook(id.get()).await,
    }
}

async fn create(
    api: &Api,
    target: &OwnerScope,
    args: &CreateArgs,
    mut config: BTreeMap<String, String>,
    header: Option<String>,
    emit: &mut Emit,
) -> Result<()> {
    // `-f url=…` loses to `--url`, and both are recorded in the same map, because the server
    // reads exactly one `url` key and silently ignoring the flag would be worse.
    config.insert("url".to_owned(), args.url.clone());
    config.insert("content_type".to_owned(), args.content_type.as_str().to_owned());

    let events = if args.event.is_empty() { vec!["push".to_owned()] } else { args.event.clone() };

    let body = CreateHookOption {
        active: Some(!args.inactive),
        authorization_header: header,
        branch_filter: args.branch_filter.clone(),
        config,
        events: Some(events.clone()),
        r#type: args.kind.clone(),
    };

    let hook = match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            api.repo().create_hook(owner, name, &body).await?
        }
        OwnerScope::Org(org) => api.org().create_hook(org, &body).await?,
        OwnerScope::Me => api.user().create_hook(&body).await?,
        OwnerScope::Global => api.admin().create_hook(&body).await?,
    };
    let created = format!("created webhook {} on {target}", hook.id);
    emit.done(&created);
    let wanted: BTreeSet<String> = events.iter().flat_map(|e| reads_back(e)).collect();
    let look = view_command(target, hook.id);
    let ended = check_applied(created, &wanted, &hook, false, &look);
    let shown = |t: &mut Table| detail(t, &hook, Url::Redacted, instance_of(api));
    support::print_and_end(ended, || emit.one(&hook, shown))
}

/// Read, modify, write — and that is not an optimization, it is the only correct shape.
///
/// `EditHookOption` has no `Option` fields, so every one of them is serialised on every PATCH.
/// Sending a default-constructed body would post `"active": false` and switch off the hook the
/// user was only renaming. Seeding from the current hook means an unspecified flag genuinely
/// means "leave it alone".
///
/// `authorization_header` is sent back as it was read. Forgejo's edit applies the field whatever it
/// holds, meaning an empty one to clear the header. Up to 17.0.4 the emptied column is never
/// written, so nothing sent here can remove a header and there is no flag that claims to; but
/// resending the stored value, which the server returns decrypted, is right with or without that.
///
/// `config` is the exception: only the keys being changed are sent. Forgejo's edit reads just
/// `url` and `content_type` from it (and, for a Slack hook, the four keys in [`SLACK_META`]), each
/// only when present, so an absent key already means "leave it alone" — and the hook's own
/// `config`, which this used to merge into, is deprecated since Forgejo 17.
async fn edit(
    api: &Api,
    target: &OwnerScope,
    args: &EditArgs,
    mut config: BTreeMap<String, String>,
    header: Option<String>,
    emit: &mut Emit,
) -> Result<()> {
    let current = get(api, target, args.id).await?;
    let everything = sent_everything(&current.events);
    if everything {
        let page = web_page(api, target, args.id)?;
        let ends = format!(
            "webhook {} reads back with every event. If it is set to all events, any edit through \
             Forgejo's API ends that, and with it the events the API cannot switch on again \
             ({ONLY_ON_THE_WEB}); a webhook given every event by name reads the same, and keeps \
             them",
            args.id
        );
        if crate::session::previews_writes() {
            support::warn(&match args.unset_all_events {
                true => ends,
                false => format!("{ends}; without --unset-all-events, the command stops here"),
            });
        } else if !args.unset_all_events {
            return Err(support::usage(format!(
                "{ends}. Change it on its page, {page}, which keeps the setting, or pass \
                 --unset-all-events to edit it here"
            )));
        }
    }

    if let Some(url) = &args.url {
        config.insert("url".to_owned(), url.clone());
    }
    if let Some(ct) = &args.content_type {
        config.insert("content_type".to_owned(), ct.as_str().to_owned());
    }
    carry_slack_meta(&current, &mut config);

    let mut wanted = edited_events(&current.events, &args.add_event, &args.remove_event);

    let active = match (args.active, args.inactive) {
        (true, _) => true,
        (_, true) => false,
        _ => current.active,
    };

    let body = EditHookOption {
        active: Some(active),
        authorization_header: Some(header.clone().unwrap_or(current.authorization_header)),
        branch_filter: Some(args.branch_filter.clone().unwrap_or(current.branch_filter)),
        config: (!config.is_empty()).then_some(config),
        events: Some(names_to_send(&wanted)),
    };

    let hook = match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            api.repo().edit_hook(owner, name, args.id.get(), &body).await?
        }
        OwnerScope::Org(org) => api.org().edit_hook(org, args.id.get(), &body).await?,
        OwnerScope::Me => api.user().edit_hook(args.id.get(), &body).await?,
        OwnerScope::Global => api.admin().edit_hook(args.id.get(), &body).await?,
    };
    let updated = format!("updated webhook {} on {target}", hook.id);
    emit.done(&updated);
    if everything {
        let lost = switched_off(&wanted, &args.add_event, &hook);
        if !lost.is_empty() {
            support::warn(&format!(
                "this edit switched off {}: webhook {} is no longer sent all events",
                lost.iter().map(String::as_str).collect::<Vec<_>>().join(", "),
                hook.id
            ));
        }
        wanted.retain(|e| !lost.contains(e));
    }
    let look = view_command(target, hook.id);
    let ended = if header.is_some_and(|h| h.is_empty()) && !hook.authorization_header.is_empty() {
        let mut steps = Steps::default();
        steps.done(updated);
        Err(steps.failed(
            "clear the Authorization header",
            support::not_made(
                "Forgejo kept the stored header; delete and recreate the webhook without one",
            )
            .look_with(look),
            [],
        ))
    } else {
        check_applied(updated, &wanted, &hook, true, &look)
    };
    let shown = |t: &mut Table| detail(t, &hook, Url::Redacted, instance_of(api));
    support::print_and_end(ended, || emit.one(&hook, shown))
}

// ------------------------------------------------------------------------------------- events

/// The events `issues` stands for in a request.
const ISSUES: [&str; 5] =
    ["issues", "issue_assign", "issue_label", "issue_milestone", "issue_comment"];

/// The events `pull_request` stands for in a request.
const PULLS: [&str; 10] = [
    "pull_request",
    "pull_request_assign",
    "pull_request_label",
    "pull_request_milestone",
    "pull_request_comment",
    "pull_request_review_approved",
    "pull_request_review_rejected",
    "pull_request_review_comment",
    "pull_request_sync",
    "pull_request_review_request",
];

fn lowercase(names: &[String]) -> Vec<String> {
    names.iter().map(|n| n.to_lowercase()).collect()
}

/// The events a hook is read back with once a request named `event`: more than one for a group,
/// and for the two names whose switch Forgejo reads back twice. A name it does not know, and
/// one of an event that has no switch of its own, is itself.
fn reads_back(event: &str) -> Vec<String> {
    let event = event.to_lowercase();
    let names: &[&str] = match &*event {
        "issues" => &ISSUES,
        "issues_only" => &["issues"],
        "pull_request" => &PULLS,
        "pull_request_only" => &["pull_request"],
        "pull_request_comment" => &["pull_request_comment", "pull_request_review_comment"],
        "pull_request_review" => &["pull_request_review_approved", "pull_request_review_rejected"],
        _ => return vec![event],
    };
    names.iter().map(|n| (*n).to_owned()).collect()
}

/// The name that switches on `event`, an event a hook was read with, and nothing outside it.
fn sent_as(event: &str) -> &str {
    match event {
        "issues" => "issues_only",
        "pull_request" => "pull_request_only",
        "pull_request_review_approved" | "pull_request_review_rejected" => "pull_request_review",
        "pull_request_review_comment" => "pull_request_comment",
        other => other,
    }
}

/// The events of a hook read with `current`, once `add` is added and `remove` removed: as a hook
/// is read, each once, in order.
fn edited_events(current: &[String], add: &[String], remove: &[String]) -> BTreeSet<String> {
    let removed: BTreeSet<String> = remove.iter().flat_map(|e| reads_back(e)).collect();
    lowercase(current)
        .into_iter()
        .chain(add.iter().flat_map(|e| reads_back(e)))
        .filter(|e| !removed.contains(e))
        .collect()
}

/// What an edit sends to leave a hook with `wanted`. Never nothing: Forgejo takes an empty list
/// for `push`, so a hook that is to have no event is sent a name that is none.
fn names_to_send(wanted: &BTreeSet<String>) -> Vec<String> {
    let names: BTreeSet<&str> = wanted.iter().map(|e| sent_as(e)).collect();
    match names.is_empty() {
        true => vec!["none".to_owned()],
        false => names.into_iter().map(str::to_owned).collect(),
    }
}

/// An error when `hook`, as the write `done` left it, does not have exactly the events `wanted`:
/// Forgejo answers success for a name it does not know, and for one it cannot change.
fn check_applied(
    done: String,
    wanted: &BTreeSet<String>,
    hook: &Hook,
    edited: bool,
    look: &Command,
) -> Result<()> {
    let has: BTreeSet<String> = lowercase(&hook.events).into_iter().collect();
    let missing = wanted.difference(&has).map(|e| (format!("switch on {e}"), e));
    let extra = has.difference(wanted).map(|e| (format!("switch off {e}"), e));
    let failed: Vec<_> = missing
        .chain(extra)
        .map(|(step, event)| {
            let e = support::not_made(why_not_applied(event, edited)).look_with(look.clone());
            (step, e)
        })
        .collect();
    if failed.is_empty() {
        return Ok(());
    }
    let mut steps = Steps::default();
    steps.done(done);
    match steps.several(failed, []) {
        Ok(e) => Err(e),
        Err(_) => Ok(()),
    }
}

/// Whether Forgejo's API sets `event` when it creates a hook and never on one that exists.
fn only_on_create(event: &str) -> bool {
    event == "package"
        || ["action_run_", "workflow_run_", "workflow_job_"].iter().any(|p| event.starts_with(p))
}

/// [`only_on_create`]'s events, for a sentence.
const ONLY_ON_THE_WEB: &str = "package, and those of action runs, workflow runs and workflow jobs";

/// Whether a hook read with `events` is taken to be set to all events: it has every event an edit
/// can set, and `package`, which none can. Not every one [`only_on_create`] names, since an older
/// Forgejo has fewer. A hook that was given all of these one by one reads the same, and is asked
/// about for nothing.
fn sent_everything(events: &[String]) -> bool {
    let has: BTreeSet<String> = lowercase(events).into_iter().collect();
    ["create", "delete", "fork", "push", "wiki", "repository", "release", "package"]
        .iter()
        .chain(&ISSUES)
        .chain(&PULLS)
        .all(|e| has.contains(*e))
}

/// The events of `wanted` that `hook` lost with its "all events" setting, less any the edit named
/// itself (`added`), whose absence is a failure.
fn switched_off(wanted: &BTreeSet<String>, added: &[String], hook: &Hook) -> BTreeSet<String> {
    let has = lowercase(&hook.events);
    let added = lowercase(added);
    wanted
        .iter()
        .filter(|e| only_on_create(e) && !has.contains(e) && !added.contains(e))
        .cloned()
        .collect()
}

/// The page of a webhook on the web, where all of it can be changed.
fn web_page(api: &Api, target: &OwnerScope, id: HookId) -> Result<String> {
    let root = support::WebUrl::from_server(api.client().web_base());
    let page = match target {
        OwnerScope::Repo(slug) => root.repo(slug)?.path("settings/hooks"),
        OwnerScope::Org(org) => root.path("org").segment(org)?.path("settings/hooks"),
        OwnerScope::Me => root.path("user/settings/hooks"),
        OwnerScope::Global => root.path("admin/hooks"),
    };
    Ok(page.segment(&id.to_string())?.as_str().to_owned())
}

/// Why Forgejo left `event` as it was.
fn why_not_applied(event: &str, edited: bool) -> &'static str {
    match event {
        "pull_request_review_approved" | "pull_request_review_rejected" => {
            "Forgejo has one switch for both; name them together as pull_request_review"
        }
        "pull_request_comment" | "pull_request_review_comment" => {
            "Forgejo has one switch for both; name them together as pull_request_comment"
        }
        _ if edited && only_on_create(event) => {
            "Forgejo's API does not change this event on an existing webhook; use the webhook's \
             page on the web, or delete the webhook and create it again"
        }
        _ => "this Forgejo does not know an event of that name, and says nothing about it",
    }
}

// ------------------------------------------------------------------------------------ helpers

/// `key=value` pairs into the untyped config map.
fn config_from(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for pair in pairs {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(support::usage(format!(
                "-f {pair:?} is not a key=value pair; webhook configuration keys are free-form, \
                 so write them as -f channel=#ci"
            )));
        };
        if key.trim().is_empty() {
            return Err(support::usage(format!("-f {pair:?} has no key before the '='")));
        }
        out.insert(key.trim().to_owned(), value.to_owned());
    }
    Ok(out)
}

/// The config key Forgejo reads the signing secret from, on create only.
const SECRET: &str = "secret";

/// `create`'s config map: the `-f` pairs, plus `--secret-file` as the `secret` key. Both spelling
/// a secret is a contradiction, refused rather than one winning.
fn create_config(args: &CreateArgs) -> Result<BTreeMap<String, String>> {
    value_file::one_stdin(&[
        ("--secret-file", args.secret_file.as_ref()),
        ("--authorization-header-file", args.authorization_header_file.as_ref()),
    ])?;
    let mut config = config_from(&args.field)?;
    if let Some(file) = &args.secret_file {
        if config.contains_key(SECRET) {
            return Err(support::usage(
                "--secret-file and -f secret=… both set the signing secret; pass one of them",
            ));
        }
        config.insert(SECRET.to_owned(), secret_file("--secret-file", file)?);
    }
    Ok(config)
}

/// The Authorization header given, as typed or from its file.
fn header(typed: Option<&String>, file: Option<&FileArg>) -> Result<Option<String>> {
    match file {
        Some(file) => secret_file("--authorization-header-file", file).map(Some),
        None => Ok(typed.cloned()),
    }
}

/// Refuse a signing secret given to an edit, which Forgejo would drop (see the module docs).
/// `again` builds each command the refusal names, on the hook's own collection.
fn refuse_secret_on_edit(
    config: &BTreeMap<String, String>,
    file: Option<&FileArg>,
    again: impl Fn(&str) -> Command,
) -> Result<()> {
    if file.is_none() && !config.contains_key(SECRET) {
        return Ok(());
    }
    Err(support::usage(format!(
        "Forgejo cannot change a hook's signing secret; delete and recreate the hook \
         (`{}` then `{}`)",
        again("webhook delete ID"),
        again("webhook create …").flag("--secret-file FILE"),
    )))
}

/// A secret named by a file flag, shaped as a token is (one trailing newline dropped). Under a
/// dry run nothing is read and the redaction mask stands in: the request it would travel in is
/// withheld anyway.
fn secret_file(flag: &'static str, file: &FileArg) -> Result<String> {
    interact::read_secret(
        Some(SecretSource::File { flag, file, shape: Shape::TrimNewline }),
        &SecretAsk {
            may_prompt: false,
            needed: Needed::Flag(flag),
            prompt: flag,
            missing: flag,
            piped: Shape::TrimNewline,
            ask: Ask::Once,
            in_dry_run: InDryRun::Mask,
        },
    )
}

/// The shell-history note for a secret typed on the command line, as `secret set -b` gives.
fn history_notes(term: &crate::output::Term, inline_header: bool, fields: &[String]) {
    if inline_header {
        support::note(
            term,
            "note: --authorization-header puts the credential in your shell history; prefer \
             --authorization-header-file",
        );
    }
    if fields.iter().any(|f| f.split_once('=').is_some_and(|(k, _)| k.trim() == SECRET)) {
        support::note(
            term,
            "note: -f secret=… puts the secret in your shell history; prefer --secret-file",
        );
    }
}

/// The keys Forgejo rebuilds a Slack hook's metadata from.
const SLACK_META: [&str; 4] = ["channel", "username", "icon_url", "color"];

/// Make a Slack edit carry all four of [`SLACK_META`] when it changes any of them.
///
/// Forgejo rebuilds a Slack hook's metadata whenever `channel` is in an edit's config, from the
/// four keys in that config, blanking any that are missing. So `-f username=x` alone would either
/// change nothing (no `channel`) or, with it, wipe the icon and colour. The keys not being changed
/// are read from the hook's `metadata`, which is where Forgejo serves them.
fn carry_slack_meta(current: &Hook, config: &mut BTreeMap<String, String>) {
    if current.r#type != "slack" || !SLACK_META.iter().any(|k| config.contains_key(*k)) {
        return;
    }
    for key in SLACK_META {
        if let Some(value) = current.metadata.get(key).and_then(serde_json::Value::as_str) {
            config.entry(key.to_owned()).or_insert_with(|| value.to_owned());
        }
    }
}

/// The instance's `host[:port]`: a delivery URL there is the instance's own.
fn instance_of(api: &Api) -> Option<&str> {
    redact::authority(api.client().web_base())
}

/// Whether a human view shows the delivery URL whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Url {
    Redacted,
    Whole,
}

/// The delivery URL as humans see it (see the module docs). A URL on another host than the
/// instance (`instance`, its `host[:port]`) may carry its credential in its path — a Slack or
/// Discord webhook, an n8n trigger — so its path and query are masked by the same rule that masks
/// request bodies ([`redact::foreign_url_path_masked`]); on the instance itself a query is shown
/// as `?…`. Userinfo and a fragment are dropped everywhere. Parsed by hand, as `redact::url` is, so
/// a URL that does not parse is hidden rather than shown with whatever it carries.
fn redacted_url(raw: &str, instance: Option<&str>) -> String {
    const HIDDEN: &str = "(unparseable URL hidden)";
    if !redact::is_single_url(raw) {
        return if raw.is_empty() { String::new() } else { HIDDEN.to_owned() };
    }
    let Some((scheme, rest)) = raw.split_once("://") else { return HIDDEN.to_owned() };
    let (rest, _fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (rest, query) = match rest.split_once('?') {
        Some((before, query)) => (before, Some(query).filter(|q| !q.is_empty())),
        None => (rest, None),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    if host.is_empty() {
        return HIDDEN.to_owned();
    }
    // Judged without the userinfo, so the masked form never carries a `<redacted>@` either.
    let bare = match query {
        Some(q) => format!("{scheme}://{host}{path}?{q}"),
        None => format!("{scheme}://{host}{path}"),
    };
    if let Some(masked) = redact::foreign_url_path_masked(instance, &bare) {
        return masked;
    }
    let query = if query.is_some() { "?…" } else { "" };
    format!("{scheme}://{host}{path}{query}")
}

fn detail(table: &mut crate::output::Table, h: &Hook, url: Url, instance: Option<&str>) {
    let shown = match url {
        Url::Redacted => redacted_url(&h.url, instance),
        Url::Whole => h.url.clone(),
    };
    table.row(["id".to_owned(), h.id.to_string()]);
    table.row(["type".to_owned(), h.r#type.clone()]);
    table.row(["url".to_owned(), shown]);
    if !h.content_type.is_empty() {
        table.row(["content_type".to_owned(), h.content_type.clone()]);
    }
    table.row(["active".to_owned(), h.active.to_string()]);
    table.row(["events".to_owned(), h.events.join(",")]);
    if !h.branch_filter.is_empty() {
        table.row(["branch_filter".to_owned(), h.branch_filter.clone()]);
    }
    if !h.authorization_header.is_empty() {
        table.row(["authorization_header", "set (hidden)"]);
    }
    // Type-specific settings: a Slack hook's channel, a Matrix hook's room, a Telegram hook's bot
    // token. `null` for the plain `forgejo` and `gitea` types.
    if let Some(meta) = h.metadata.as_object() {
        for (key, value) in meta {
            let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
            let shown = match redact::is_sensitive_body_key(key, Some(&text)) {
                true if !text.is_empty() => redact::MASK.to_owned(),
                _ => redact::url(&text).into_owned(),
            };
            table.row([format!("metadata.{key}"), shown]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    fn scope(org: Option<&str>, user: bool, global: bool) -> ScopeArgs {
        ScopeArgs { org: org.map(str::to_owned), user, global }
    }

    fn repo_target() -> OwnerScope {
        OwnerScope::Repo(RepoSlug::new("acme", "widget"))
    }

    const ONE_HOOK: &str = r#"[{"id":4,"type":"forgejo","active":true,
        "events":["push","pull_request"],
        "url":"https://ci.example/hook","content_type":"json",
        "config":{"url":"https://ci.example/hook","content_type":"json"}}]"#;

    /// Bug this prevents: the scope flags all reaching the same collection, so `--global` quietly
    /// lists the repository's hooks. Four flags, four paths, asserted on the wire.
    #[tokio::test]
    async fn each_scope_reaches_its_own_collection() {
        for (target, path) in [
            (repo_target(), "/api/v1/repos/acme/widget/hooks"),
            (OwnerScope::Org("acme".into()), "/api/v1/orgs/acme/hooks"),
            (OwnerScope::Me, "/api/v1/user/hooks"),
            (OwnerScope::Global, "/api/v1/admin/hooks"),
        ] {
            let fake = Arc::new(testing::on(
                FakeTransport::new(),
                "GET",
                path,
                testing::one_page(ONE_HOOK),
            ));
            let api = testing::api(fake.clone());
            let globals = GlobalOpts::default();
            let buf = crate::output::capture::Buffer::default();
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::piped(),
                &buf,
            );
            list(&api, &target, &globals, &mut emit).await.unwrap();
            assert_eq!(testing::calls(&fake, "GET", path).len(), 1, "{target:?}");
            assert_eq!(
                buf.text(),
                // Another host than the instance: its path may be the credential.
                "4\tforgejo\thttps://ci.example/<redacted>\tpush,pull_request\tactive\n"
            );
        }
    }

    /// Bug this prevents: honouring `CreateHookOption`'s own default of `active: false`, which
    /// creates a webhook that looks configured and delivers nothing.
    #[tokio::test]
    async fn create_defaults_to_active_with_a_push_event() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/repos/acme/widget/hooks",
            Canned::json(201, r#"{"id":9,"type":"forgejo","active":true,"events":["push"]}"#),
        ));
        let api = testing::api(fake.clone());
        let args = CreateArgs {
            url: "https://ci.example/hook".into(),
            kind: "forgejo".into(),
            event: Vec::new(),
            content_type: "json".into(),
            branch_filter: None,
            authorization_header: None,
            authorization_header_file: None,
            secret_file: None,
            field: Vec::new(),
            inactive: false,
            scope: scope(None, false, false),
        };
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            &buf,
        );
        create(&api, &repo_target(), &args, BTreeMap::new(), None, &mut emit).await.unwrap();

        let body: serde_json::Value =
            serde_json::from_str(&fake.calls()[0].body_str()).expect("a JSON body");
        assert_eq!(body["active"], serde_json::json!(true));
        assert_eq!(body["events"], serde_json::json!(["push"]));
        assert_eq!(body["config"]["url"], serde_json::json!("https://ci.example/hook"));
        assert_eq!(body["config"]["content_type"], serde_json::json!("json"));
    }

    /// Bug this prevents: `-f` pairs being dropped, or a typed flag being overwritten by the
    /// free-form map. The config is an untyped object, so both have to land in it and `--url`
    /// has to win.
    #[tokio::test]
    async fn free_form_config_and_the_url_flag_share_one_map() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/user/hooks",
            Canned::json(201, r#"{"id":1,"events":["push"]}"#),
        ));
        let api = testing::api(fake.clone());
        let args = CreateArgs {
            url: "https://real.example/hook".into(),
            kind: "matrix".into(),
            event: vec!["push".into()],
            content_type: "json".into(),
            branch_filter: None,
            authorization_header: None,
            authorization_header_file: None,
            secret_file: None,
            field: vec!["url=https://ignored.example".into(), "secret=hunter2".into()],
            inactive: true,
            scope: scope(None, true, false),
        };
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            &buf,
        );
        let config = config_from(&args.field).unwrap();
        create(&api, &OwnerScope::Me, &args, config, None, &mut emit).await.unwrap();

        let body: serde_json::Value = serde_json::from_str(&fake.calls()[0].body_str()).unwrap();
        assert_eq!(body["config"]["url"], serde_json::json!("https://real.example/hook"));
        assert_eq!(body["config"]["secret"], serde_json::json!("hunter2"));
        assert_eq!(body["active"], serde_json::json!(false));
        // `matrix` is absent from the spec this build was generated from, and must still reach
        // the wire verbatim rather than falling back to a default type.
        assert_eq!(body["type"], serde_json::json!("matrix"));
    }

    /// Bug this prevents: a default-constructed `EditHookOption` deactivating the hook and
    /// erasing its events, because none of its fields is an `Option` and all of them serialise.
    #[tokio::test]
    async fn edit_preserves_everything_it_was_not_asked_to_change() {
        let fake = FakeTransport::new();
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/acme/widget/hooks/4",
            Canned::json(
                200,
                r#"{"id":4,"type":"forgejo","active":true,"branch_filter":"main",
                    "events":["push","issues"],"url":"https://old.example","content_type":"json",
                    "config":{"url":"https://old.example","content_type":"json"},"metadata":null}"#,
            ),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/acme/widget/hooks/4",
            Canned::json(200, r#"{"id":4,"active":true,"events":["push","release"]}"#),
        ));
        let api = testing::api(fake.clone());
        let args = EditArgs {
            id: HookId::new(4),
            url: Some("https://new.example".into()),
            content_type: None,
            add_event: vec!["release".into()],
            remove_event: vec!["issues".into()],
            branch_filter: None,
            authorization_header: None,
            authorization_header_file: None,
            secret_file: None,
            field: Vec::new(),
            unset_all_events: false,
            active: false,
            inactive: false,
            scope: scope(None, false, false),
        };
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            &buf,
        );
        edit(&api, &repo_target(), &args, BTreeMap::new(), None, &mut emit).await.unwrap();

        let patch = fake.calls_to_patch();
        let body: serde_json::Value = serde_json::from_str(&patch).unwrap();
        assert_eq!(body["active"], serde_json::json!(true), "the hook must stay switched on");
        assert_eq!(body["branch_filter"], serde_json::json!("main"));
        // Only what changed goes in `config`: Forgejo reads each key only when present, so the
        // unchanged content type is left out rather than echoed back.
        assert_eq!(body["config"], serde_json::json!({"url": "https://new.example"}));
        assert_eq!(body["events"], serde_json::json!(["push", "release"]));
    }

    /// Forgejo rebuilds a Slack hook's metadata from all four keys whenever `channel` is in the
    /// edit, so changing one must carry the other three, read from the hook's `metadata`. A
    /// non-Slack hook, or an edit touching none of the four, is left exactly as given.
    #[test]
    fn a_slack_edit_carries_the_metadata_it_was_not_asked_to_change() {
        let slack: Hook = serde_json::from_value(serde_json::json!({
            "id": 4, "type": "slack",
            "metadata": {"channel": "#ci", "username": "bot", "icon_url": "https://i", "color": "good"},
        }))
        .unwrap();
        let mut config = BTreeMap::from([("username".to_owned(), "renamed".to_owned())]);
        carry_slack_meta(&slack, &mut config);
        assert_eq!(
            config,
            BTreeMap::from([
                ("channel".to_owned(), "#ci".to_owned()),
                ("color".to_owned(), "good".to_owned()),
                ("icon_url".to_owned(), "https://i".to_owned()),
                ("username".to_owned(), "renamed".to_owned()),
            ])
        );

        let mut url_only = BTreeMap::from([("url".to_owned(), "https://x".to_owned())]);
        carry_slack_meta(&slack, &mut url_only);
        assert_eq!(url_only.len(), 1, "a URL edit dragged the metadata along: {url_only:?}");

        let plain: Hook =
            serde_json::from_value(serde_json::json!({"id": 5, "type": "forgejo"})).unwrap();
        let mut config = BTreeMap::from([("channel".to_owned(), "#x".to_owned())]);
        carry_slack_meta(&plain, &mut config);
        assert_eq!(config.len(), 1, "{config:?}");
    }

    trait PatchBody {
        fn calls_to_patch(&self) -> String;
    }

    impl PatchBody for FakeTransport {
        fn calls_to_patch(&self) -> String {
            self.calls()
                .into_iter()
                .find(|c| c.method == "PATCH")
                .expect("a PATCH was sent")
                .body_str()
        }
    }

    #[test]
    fn a_config_pair_without_an_equals_is_a_usage_error() {
        assert_eq!(config_from(&["secret".to_owned()]).unwrap_err().exit_code(), 2);
        assert_eq!(config_from(&["=x".to_owned()]).unwrap_err().exit_code(), 2);
        // A value containing `=` is legal and is not split twice.
        let map = config_from(&["secret=a=b".to_owned()]).unwrap();
        assert_eq!(map.get("secret").map(String::as_str), Some("a=b"));
    }

    /// Bug this prevents: `--add-event push --remove-event push` silently meaning "remove". It is
    /// refused before any request, however either is cased: Forgejo reads them alike.
    #[test]
    fn the_same_event_added_and_removed_is_refused_before_any_request() {
        let argv = ["webhook", "edit", "4", "--add-event", "push", "--remove-event", "Push"];
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            err.to_string().contains("`--add-event push` and `--remove-event push` cancel out"),
            "{err}"
        );
        assert_eq!(fake.call_count(), 0, "sent {:?}", fake.calls());
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const HOOK: &str = r#"{"id":4,"type":"forgejo","url":"https://ci.test/hook","content_type":"json","config":{"url":"https://ci.test/hook","content_type":"json"},"events":["push"],"active":true}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let list = format!("[{HOOK}]");
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/hooks", t::one_page(&list));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/hooks", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/hooks/4", Canned::json(200, HOOK));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/hooks", Canned::json(201, HOOK));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/hooks/4", Canned::json(200, HOOK));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/hooks/4", t::empty());
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/hooks/4/tests", t::empty());

        let runs: [&[&str]; 15] = [
            &["webhook", "list"],
            &["webhook", "list", "--json", "id,active"],
            &["webhook", "list", "--jq", ".[].config.url"],
            &["webhook", "list", "--json"],
            &["webhook", "list", "--org", "acme"],
            &["webhook", "list", "--org", "acme", "--json", "id"],
            &["webhook", "view", "4"],
            &["webhook", "view", "4", "--json", "events"],
            &["webhook", "create", "--url", "https://ci.test/hook"],
            &["webhook", "create", "--url", "https://ci.test/hook", "--jq", ".id"],
            &["webhook", "edit", "4", "--url", "https://ci.test/hook"],
            &["webhook", "edit", "4", "--inactive", "--json", "id"],
            &["webhook", "delete", "4", "--yes"],
            &["webhook", "delete", "4", "--yes", "--json", "id"],
            &["webhook", "test", "4", "--jq", "."],
        ];
        let fake = Arc::new(fake);
        insta::assert_snapshot!(t::output_report(&runs, &fake, t::checkout));

        // `--output` gets what stdout would have, and stdout gets nothing.
        let (printed, saved) = t::printed_and_saved(&["webhook", "view", "4"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());
    }
}

#[cfg(test)]
mod files_events_and_urls {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    const HOOK: &str = r#"{"id":4,"type":"forgejo","active":true,"events":["push"],
        "url":"https://user:pw@ci.test/hook?token=abc","content_type":"json",
        "authorization_header":"Bearer st0red",
        "config":{"url":"https://user:pw@ci.test/hook?token=abc","content_type":"json"}}"#;

    fn forge() -> Arc<FakeTransport> {
        let fake =
            t::on(t::transport(), "POST", "/api/v1/repos/o/r/hooks", Canned::json(201, HOOK));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/hooks", t::one_page(&format!("[{HOOK}]")));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/hooks/4", Canned::json(200, HOOK));
        Arc::new(t::on(fake, "PATCH", "/api/v1/repos/o/r/hooks/4", Canned::json(200, HOOK)))
    }

    fn file(dir: &tempfile::TempDir, name: &str, contents: &str) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path.display().to_string()
    }

    fn sent(fake: &FakeTransport, method: &str) -> Vec<serde_json::Value> {
        fake.calls()
            .into_iter()
            .filter(|c| c.method.as_str() == method)
            .map(|c| serde_json::from_str(&c.body_str()).expect("a JSON body"))
            .collect()
    }

    #[test]
    fn redacted_url_drops_what_can_be_a_credential() {
        let here = Some("git.example.org");
        let masked = forgejo_core::http::redact::MASK;
        let cases = [
            // On the instance itself: no userinfo, the query as `?…`, the path kept.
            ("https://u:pw@git.example.org/hook?token=abc", "https://git.example.org/hook?…"),
            ("https://git.example.org/a/b", "https://git.example.org/a/b"),
            ("https://git.example.org/hook?", "https://git.example.org/hook"),
            ("https://git.example.org/hook#frag", "https://git.example.org/hook"),
            // Anywhere else, whatever the hook's type, the path and query may be the credential.
            (
                "https://hooks.slack.com/services/T0/B0/secret",
                &format!("https://hooks.slack.com/{masked}"),
            ),
            ("https://n8n.example/webhook/3f2a-token", &format!("https://n8n.example/{masked}")),
            (
                "https://user:pw@example.com/hook?token=abc",
                &format!("https://example.com/{masked}"),
            ),
            ("https://TOKEN@example.com/", "https://example.com/"),
            ("not a url", "(unparseable URL hidden)"),
            ("https://@/x", "(unparseable URL hidden)"),
            ("", ""),
        ];
        for (raw, want) in cases {
            assert_eq!(redacted_url(raw, here), want, "{raw}");
        }
    }

    /// Bug this prevents: a `forgejo`-type hook pointed at Slack or n8n showing the token in its
    /// path, because the old rule keyed on the hook's type rather than on where it delivers.
    #[test]
    fn a_forgejo_type_hook_posting_elsewhere_is_masked_by_destination() {
        let hooks = r#"[{"id":1,"type":"forgejo","active":true,"events":["push"],"url":"https://hooks.slack.com/services/T0/B0/xoxb-secret"},
                        {"id":2,"type":"forgejo","active":true,"events":["push"],"url":"https://n8n.example/webhook/n8n-secret"}]"#;
        let fake = std::sync::Arc::new(crate::cmd::support::testing::on(
            forgejo_core::http::FakeTransport::new(),
            "GET",
            "/api/v1/repos/o/r/hooks",
            crate::cmd::support::testing::one_page(hooks),
        ));
        let (result, out) = crate::cmd::support::testing::run_captured(
            &["webhook", "list"],
            fake,
            crate::cmd::support::testing::checkout,
        );
        result.unwrap();
        assert!(!out.contains("xoxb-secret") && !out.contains("n8n-secret"), "{out}");
        assert!(
            out.contains("https://hooks.slack.com/") && out.contains("https://n8n.example/"),
            "{out}"
        );
    }

    /// Human output never shows the URL's credentials; `--reveal-url` and `--json` do.
    #[test]
    fn human_views_redact_and_reveal_url_and_json_do_not() {
        let fake = forge();
        let (r, out) = t::run_captured(&["webhook", "list"], fake.clone(), t::checkout);
        r.unwrap();
        assert!(out.contains("https://ci.test/<redacted>"), "{out}");
        assert!(!out.contains("pw") && !out.contains("abc"), "{out}");

        let (r, out) = t::run_captured(&["webhook", "view", "4"], fake.clone(), t::checkout);
        r.unwrap();
        assert!(!out.contains("pw") && !out.contains("abc"), "{out}");
        assert!(out.contains("set (hidden)") && !out.contains("st0red"), "{out}");

        let (r, out) =
            t::run_captured(&["webhook", "view", "4", "--reveal-url"], fake.clone(), t::checkout);
        r.unwrap();
        assert!(out.contains("https://user:pw@ci.test/hook?token=abc"), "{out}");

        let (r, out) =
            t::run_captured(&["webhook", "view", "4", "--json", "config"], fake, t::checkout);
        r.unwrap();
        assert!(out.contains("https://user:pw@ci.test/hook?token=abc"), "{out}");
    }

    #[test]
    fn secret_file_goes_into_config_secret_and_never_into_output() {
        let dir = tempfile::tempdir().unwrap();
        let secret = file(&dir, "secret", "s3cr3t-value\n");
        let header = file(&dir, "header", "Bearer h3ad3r-value\n");
        let fake = forge();
        let (r, out) = t::run_captured(
            &[
                "webhook",
                "create",
                "--url",
                "https://ci.test/hook",
                "--secret-file",
                &secret,
                "--authorization-header-file",
                &header,
                "--debug",
            ],
            fake.clone(),
            t::checkout,
        );
        r.unwrap();
        let [body] = sent(&fake, "POST").try_into().expect("one POST");
        assert_eq!(body["config"]["secret"], "s3cr3t-value", "one trailing newline dropped");
        assert_eq!(body["authorization_header"], "Bearer h3ad3r-value");
        assert!(!out.contains("s3cr3t") && !out.contains("h3ad3r"), "{out}");
    }

    /// A dry run reads neither file and masks both fields in its report.
    #[test]
    fn a_dry_run_reads_no_secret_file() {
        let fake = forge();
        let err = t::run_argv(
            &[
                "webhook",
                "create",
                "--url",
                "https://ci.test/hook",
                "--secret-file",
                "/nonexistent/fjo/secret",
                "--dry-run",
            ],
            fake.clone(),
            t::checkout,
        )
        .expect_err("the in-process run ends at the withheld write");
        // Reaching the write at all proves the missing file was never opened.
        assert!(forgejo_core::dry_run::withheld(&err), "{err:?}");
        assert!(sent(&fake, "POST").is_empty());
    }

    #[test]
    fn two_dashes_are_refused_before_any_request() {
        let fake = forge();
        let err = t::run_argv(
            &[
                "webhook",
                "create",
                "--url",
                "https://ci.test/hook",
                "--secret-file",
                "-",
                "--authorization-header-file",
                "-",
            ],
            fake.clone(),
            t::checkout,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("both read stdin"), "{err}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    #[test]
    fn a_secret_file_and_a_secret_field_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let secret = file(&dir, "secret", "x");
        let fake = forge();
        let err = t::run_argv(
            &[
                "webhook",
                "create",
                "--url",
                "https://ci.test/hook",
                "--secret-file",
                &secret,
                "-f",
                "secret=y",
            ],
            fake.clone(),
            t::checkout,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(t::requests(&fake).is_empty());
    }

    /// Forgejo's `editHook` ignores `config.secret`, so an edit carrying one is refused rather
    /// than reported as done. Nothing is sent, not even the GET.
    #[test]
    fn edit_with_secret_is_refused_naming_recreate() {
        let dir = tempfile::tempdir().unwrap();
        let secret = file(&dir, "secret", "x");
        for extra in [["--secret-file", secret.as_str()], ["-f", "secret=x"]] {
            let fake = forge();
            let mut argv = vec!["webhook", "edit", "4"];
            argv.extend(extra);
            let err = t::run_argv(&argv, fake.clone(), t::checkout).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{argv:?}");
            assert!(err.to_string().contains("recreate"), "{err}");
            assert!(t::requests(&fake).is_empty(), "{argv:?}: {:?}", t::requests(&fake));
        }
    }

    /// The recreate advice names the hook's collection again, so the pasted commands act on the
    /// same hooks the edit was for.
    #[test]
    fn the_recreate_advice_keeps_the_scope() {
        for (scope, expect) in [
            (vec!["--org", "acme"], "--org acme"),
            (vec!["--global"], "--global"),
            (vec!["-R", "acme/site"], "-R acme/site"),
        ] {
            let mut argv = vec!["webhook", "edit", "4", "-f", "secret=x"];
            argv.extend(&scope);
            let err = t::run_argv(&argv, forge(), t::checkout).unwrap_err().to_string();
            assert!(err.contains(&format!("fjo webhook delete ID {expect}`")), "{err}");
            assert!(err.contains(&format!("{expect} --secret-file FILE")), "{err}");
        }
    }

    #[test]
    fn an_edit_stores_the_header_of_a_file_and_keeps_the_stored_one_without() {
        let dir = tempfile::tempdir().unwrap();
        let header = file(&dir, "header", "Bearer from-file\n");
        let fake = forge();
        t::run_argv(
            &["webhook", "edit", "4", "--authorization-header-file", &header, "--active"],
            fake.clone(),
            t::checkout,
        )
        .unwrap();
        let [patch] = sent(&fake, "PATCH").try_into().expect("one PATCH");
        assert_eq!(patch["authorization_header"], "Bearer from-file");

        let fake = forge();
        t::run_argv(&["webhook", "edit", "4", "--active"], fake.clone(), t::checkout).unwrap();
        assert_eq!(sent(&fake, "PATCH")[0]["authorization_header"], "Bearer st0red");
    }

    /// Forgejo 17.0.3 keeps the stored header when an edit empties it: success would be a lie.
    #[test]
    fn a_header_forgejo_kept_is_reported() {
        let argv = ["webhook", "edit", "4", "--authorization-header", ""];
        let err = t::run_argv(&argv, forge(), t::checkout).unwrap_err().to_string();
        assert!(err.contains("updated webhook 4"), "{err}");
    }

    /// A Telegram hook's `metadata` holds its bot token.
    #[test]
    fn a_token_in_the_metadata_is_masked() {
        let hook = r#"{"id":4,"type":"telegram","active":true,"events":["push"],
            "url":"https://api.telegram.org/botT0KEN/sendMessage?chat_id=7",
            "metadata":{"bot_token":"T0KEN","chat_id":"7","thread_id":""}}"#;
        let fake =
            t::on(t::transport(), "GET", "/api/v1/repos/o/r/hooks/4", Canned::json(200, hook));
        let (r, out) = t::run_captured(&["webhook", "view", "4"], Arc::new(fake), t::checkout);
        r.unwrap();
        assert!(!out.contains("T0KEN"), "{out}");
        assert!(out.contains("metadata.chat_id\t7"), "{out}");
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    /// Bug this prevents: an edit of one thing switching on every issue and pull request event,
    /// because the names a hook is read with mean whole groups in a request.
    #[test]
    fn an_edit_sends_back_the_events_a_hook_has_and_no_others() {
        type Case<'a> = (&'a [&'a str], &'a [&'a str], &'a [&'a str], &'a [&'a str]);
        let cases: &[Case] = &[
            (&["push", "issues"], &[], &[], &["issues_only", "push"]),
            (&["pull_request"], &["Release"], &[], &["pull_request_only", "release"]),
            (
                &["pull_request_review_approved", "pull_request_review_rejected"],
                &[],
                &[],
                &["pull_request_review"],
            ),
            (
                &["pull_request_comment", "pull_request_review_comment"],
                &[],
                &[],
                &["pull_request_comment"],
            ),
            // A group is added and removed whole, and the bare event on its own.
            (&["push", "issues", "issue_label"], &[], &["issues"], &["push"]),
            (&["issues", "issue_label"], &[], &["issues_only"], &["issue_label"]),
            (
                &[],
                &["issues"],
                &["issue_comment"],
                &["issue_assign", "issue_label", "issue_milestone", "issues_only"],
            ),
            // Forgejo reads an empty list as `push`.
            (&["push"], &[], &["push"], &["none"]),
        ];
        for (current, add, remove, want) in cases {
            let events = edited_events(&names(current), &names(add), &names(remove));
            assert_eq!(names_to_send(&events), names(want), "{current:?} +{add:?} -{remove:?}");
        }
    }

    /// Bug this prevents: `created webhook 4`, exit 0, for an event the hook does not have.
    #[test]
    fn an_event_forgejo_left_as_it_was_is_an_error_that_says_so() {
        let create = ["webhook", "create", "--url", "https://ci.test/hook", "-e", "push", "-e"];
        let cases: [(Vec<&str>, &str, &str); 3] = [
            ([&create[..], &["psuh"]].concat(), "psuh", "does not know"),
            ([&create[..], &["package"]].concat(), "package", "does not know"),
            (vec!["webhook", "edit", "4", "--add-event", "package"], "package", "delete the"),
        ];
        for (argv, event, why) in cases {
            let (r, out) = t::run_captured(&argv, forge(), t::checkout);
            let err = r.unwrap_err();
            let forgejo_core::ErrorKind::PartlyDone { what, failed, .. } = err.kind() else {
                panic!("{argv:?}: {err:?}")
            };
            assert!(what.contains("webhook 4 on o/r"), "{what}");
            assert_eq!(failed[0].0, format!("switch on {event}"));
            assert!(format!("{:?}", failed[0].1).contains(why), "{:?}", failed[0].1);
            assert!(out.contains("events\tpush"), "the hook is still printed: {out}");
        }
    }

    /// What a hook set to all events is read with, and what an edit leaves of it.
    fn everything(last: &[&str]) -> String {
        let basic = ["create", "delete", "fork", "push", "wiki", "repository", "release"];
        let events: Vec<&str> =
            basic.iter().chain(&ISSUES).chain(&PULLS).chain(last).copied().collect();
        let hook = serde_json::json!({"id": 4, "type": "forgejo", "active": true, "events": events,
            "url": "https://ci.test/hook", "content_type": "json"});
        hook.to_string()
    }

    /// Bug this prevents: `webhook edit --url` on a hook set to all events quietly ending the
    /// setting, and with it the events no edit can switch on again.
    #[test]
    fn a_hook_sent_everything_is_edited_only_when_told_to() {
        for (scope, api, page) in [
            (&["-R", "o/r"][..], "repos/o/r/hooks/4", "https://forge.test/o/r/settings/hooks/4"),
            (&["--org", "acme"], "orgs/acme/hooks/4", "/org/acme/settings/hooks/4"),
            (&["--user"], "user/hooks/4", "/user/settings/hooks/4"),
            (&["--global"], "admin/hooks/4", "/admin/hooks/4"),
        ] {
            let path = format!("/api/v1/{api}");
            let before = everything(&["package", "workflow_run_failure"]);
            let fake = t::on(t::transport(), "GET", &path, Canned::json(200, &before));
            let fake = Arc::new(t::on(fake, "PATCH", &path, Canned::json(200, everything(&[]))));
            let run = |more: &[&str]| {
                let argv = [&["webhook", "edit", "4", "--url", "https://new.test"], scope, more];
                t::run_captured(&argv.concat(), fake.clone(), t::checkout).0
            };
            for more in [&[][..], &["--remove-event", "wiki"]] {
                let e = run(more).unwrap_err();
                assert_eq!(e.exit_code(), 2, "{e}");
                assert!(e.to_string().contains(page), "{e}");
                assert!(e.to_string().contains("--unset-all-events"), "{e}");
                assert!(e.to_string().contains("given every event by name reads the same"), "{e}");
            }
            assert!(sent(&fake, "PATCH").is_empty(), "an edit was sent: {scope:?}");
            assert!(forgejo_core::dry_run::withheld(&run(&["--dry-run"]).unwrap_err()));

            // Told to, it goes through, and what the setting had switched on is not a failure…
            run(&["--unset-all-events"]).unwrap();
            assert_eq!(sent(&fake, "PATCH").len(), 1);
            // …except for an event the edit asked for by name.
            let e = run(&["--unset-all-events", "--add-event", "package"]).unwrap_err();
            assert!(format!("{e:?}").contains("switch on package"), "{e:?}");
        }
    }

    #[test]
    fn the_events_an_edit_switched_off_are_named() {
        let wanted = names(&["package", "push", "workflow_job_failure"]).into_iter().collect();
        let hook: Hook = serde_json::from_value(serde_json::json!({"events": ["push"]})).unwrap();
        let lost = switched_off(&wanted, &names(&["Package"]), &hook);
        assert_eq!(lost.into_iter().collect::<Vec<_>>(), ["workflow_job_failure"]);
        // A hook without one of them was given its events by name, and keeps them.
        assert!(!sent_everything(&names(&["push", "package"])));
    }

    #[test]
    fn a_header_typed_and_from_a_file_conflict() {
        use clap::Parser as _;
        #[derive(Debug, clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: EditArgs,
        }
        let argv = ["fjo", "4", "--authorization-header-file", "f", "--authorization-header", "x"];
        let err = Harness::try_parse_from(argv).expect_err("contradictory");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}
