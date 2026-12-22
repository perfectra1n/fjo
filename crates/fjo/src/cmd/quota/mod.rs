//! `fjo quota` — storage quotas.
//!
//! **Forgejo-only.** Not in Gitea, and nothing remotely like it in GitHub, so there is no `gh` or
//! `tea` command to imitate here and no muscle memory to respect. The shape below is chosen to
//! answer one question well.
//!
//! # The question
//!
//! Someone pushes, and gets `413 Payload Too Large`. [`forgejo_core::ErrorKind::QuotaExceeded`]
//! already tells them the cause is a quota and points them here. `fjo quota status` has to
//! finish the sentence: *which* limit, how far over, and what is taking the space.
//!
//! That is harder than printing the API's response, for a reason worth stating: the API returns
//! the **leaves** of the usage tree (`used.size.repos.public`, `used.size.git.LFS`, …) while a
//! rule is written against an **aggregate** (`size:all`, `size:git:all`). There is no
//! `used.size.all` field. So comparing usage to limits requires the composition in [`subject`],
//! and without it the answer is a wall of numbers that do not line up with any rule.
//!
//! # The misconception the command exists to correct
//!
//! A quota is not a repository-size limit. `size:all` counts LFS objects, registry packages,
//! release assets, issue attachments and Actions artifacts **together with** the git data. A
//! 20 MiB repository can be over a 1 GiB quota, and the 413 will not say why. So the human view
//! always prints the full breakdown, even when only one category is non-zero.
//!
//! # A group refuses what its rules leave out
//!
//! Before it stores something, Forgejo asks the account's groups about one subject, and goes on
//! only if one of them has a rule that covers the subject and has room (`GroupList.Evaluate` in
//! `models/quota/group.go`). The instance's default limit is for accounts in no group. So a group
//! without rules, or with a rule on LFS alone, does not leave its members without a limit: it
//! refuses them every push. [`subject::refused`] is what a set of rules leaves out, and the
//! commands that make such a rule or group, or put somebody in one, say so.

pub(crate) mod size;
pub(crate) mod subject;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_model::{QuotaGroup, QuotaInfo, QuotaRuleInfo};

use crate::args::{ByteLimit, UserArg, YesArg, bytes};
use crate::cmd::support::render::dash;
use crate::cmd::support::{self, Emit, Fetched, FieldTable, Prepared, Window};
use crate::global::GlobalOpts;
use crate::output::{Table, Term};
use crate::runtime::Runtime;

const INFO_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_QUOTA_INFO);
const RULE_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_QUOTA_RULE_INFO);
const GROUP_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_QUOTA_GROUP);
const USER_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_USER);

const LONG_ABOUT: &str = "\
Show storage usage and manage quotas.

Quotas apply to users or organizations, not individual repositories. size:all
includes repositories, LFS objects, packages, attachments, and Actions artifacts.
A limit of -1 means unlimited.

Subjects:
  size:all                          all storage
  size:repos:all                    Git repositories
  size:repos:public                 public ones
  size:repos:private                private ones
  size:git:all                      repositories and LFS
  size:git:lfs                      LFS objects
  size:assets:all                   attachments, artifacts, and packages
  size:assets:attachments:all       issue, comment, and release attachments
  size:assets:attachments:issues    issue and comment attachments
  size:assets:attachments:releases  release attachments
  size:assets:artifacts             Actions artifacts
  size:assets:packages:all          packages
  size:assets:wiki                  wiki changes; every wiki counts as 0 bytes

The limit of a rule on several subjects is on their sum. Usage has to stay below
it: at the limit, Forgejo refuses already.

An account in a quota group may store only what a rule of its groups covers: a
group without rules refuses its members every push and upload. So give each group
a rule on size:all. Within a group every rule that covers something has to have
room for it; of several groups, one that allows it is enough. An account in no group has the instance's default limit.

  fjo quota status                    # your usage against the rules that apply to you
  fjo quota status --org acme         # an organization's
  fjo quota rules list                # the rules that apply to you
  fjo quota groups list               # the groups you are in
  fjo quota rules list --all          # every rule on the instance (admin)";

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    #[command(about = "Usage against the rules that apply")]
    Status(StatusArgs),
    /// Quota rules: a limit and the subjects it covers
    #[command(subcommand, visible_alias = "rule")]
    #[command(mut_subcommand("create", |c| c.mut_arg("subject", |a| a.required(true))))]
    Rules(RulesCmd),
    /// Quota groups: named bundles of rules, with users in them
    #[command(subcommand, visible_alias = "group")]
    Groups(GroupsCmd),
}

/// `fjo admin quota`: the rules and groups of `fjo quota`, where a list is always the whole
/// instance's.
#[derive(Debug, Subcommand)]
pub enum AdminCmd {
    /// Quota rules: a limit and the subjects it covers
    #[command(subcommand, visible_alias = "rules")]
    #[command(mut_subcommand("list", |c| for_admins(c, "Every quota rule on this instance")))]
    Rule(RulesCmd),
    /// Quota groups: named bundles of rules, with users in them
    #[command(subcommand, visible_alias = "groups")]
    #[command(mut_subcommand("list", |c| for_admins(c, "Every quota group on this instance")))]
    Group(GroupsCmd),
}

/// `list` as an administrator sees it: `--all` is taken, and says nothing new.
fn for_admins(list: clap::Command, about: &'static str) -> clap::Command {
    list.about(about).mut_arg("all", |a| a.hide(true))
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show usage against the quota rules for a user or organization.

No checkout is required. A rule on several subjects limits their sum, which is what the USED
column has. Below the rules it says what Forgejo refuses the account, if anything.")]
pub struct StatusArgs {
    /// An organization's quota instead of your own
    #[arg(long, value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: Option<String>,

    /// Another user's quota; needs admin. `@me` is you
    #[arg(long, value_name = "USER", conflicts_with = "org")]
    pub user: Option<UserArg>,
}

#[derive(Debug, Subcommand)]
pub enum RulesCmd {
    /// The rules that apply to you, or every rule with --all
    List(RulesListArgs),
    /// One rule (admin)
    View(NameArgs),
    #[command(about = "Create a rule (admin)")]
    Create(RuleCreateArgs),
    #[command(about = "Change a rule's limit or subjects (admin)")]
    Edit(RuleEditArgs),
    /// Delete a rule, removing it from every group that used it (admin)
    Delete(DeleteNameArgs),
}

#[derive(Debug, ClapArgs)]
pub struct RulesListArgs {
    /// Every rule on the instance, not just yours; needs admin
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, ClapArgs)]
pub struct NameArgs {
    /// Rule or group name
    #[arg(value_name = "NAME")]
    pub name: String,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteNameArgs {
    /// Rule or group name
    #[arg(value_name = "NAME")]
    pub name: String,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a quota rule (admin required).

It applies to the users in the groups that have it: attach it with
`fjo quota groups add-rule GROUP RULE`.

  fjo quota rules create small --bytes 1GiB --subject size:all
  fjo quota rules create exempt --bytes unlimited --subject size:all

Forgejo refuses the users of a group whatever none of its rules covers. So a rule
on less than size:all belongs in a group that has one on size:all as well:

  fjo quota rules create no-lfs --bytes 0 --subject size:git:lfs
  fjo quota groups create no-lfs-users --rule exempt --rule no-lfs")]
pub struct RuleCreateArgs {
    /// Rule name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// The limit: 1GiB, 500MB, 1048576, or `unlimited` / -1. 0 means nothing may be stored
    ///
    /// Units are powers of 1024, however they are written: 10GB is 10GiB. (Forgejo's own app.ini
    /// reads GB as 10^9 bytes.) `--limit` is reserved for result counts.
    #[arg(long = "bytes", value_name = "SIZE", allow_hyphen_values = true)]
    pub limit: ByteLimit,

    /// What it covers, e.g. size:all or size:git:lfs; repeatable. `fjo quota --help` lists them
    ///
    /// The limit is on the sum of all of them. For a limit on each, make a rule for each.
    ///
    /// A group in which no rule has a subject refuses its users every push and upload.
    #[arg(long, value_name = "SUBJECT")]
    pub subject: Vec<String>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Edit a quota rule (admin required).

--subject replaces the full subject list. Omitted settings keep their current values.")]
pub struct RuleEditArgs {
    /// Rule to change
    #[arg(value_name = "NAME")]
    pub name: String,

    /// New limit. `--bytes`, not `--limit`; see `quota rules create`.
    #[arg(long = "bytes", value_name = "SIZE", allow_hyphen_values = true)]
    pub limit: Option<ByteLimit>,

    /// Replace the subject list; repeatable
    #[arg(long, value_name = "SUBJECT")]
    pub subject: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum GroupsCmd {
    /// The groups you are in, or every group with --all
    List(GroupsListArgs),
    /// One group and its rules (admin)
    View(NameArgs),
    #[command(about = "Create a group, optionally with rules already attached (admin)")]
    Create(GroupCreateArgs),
    /// Delete a group; its members lose the quota it applied (admin)
    Delete(DeleteNameArgs),
    /// Attach an existing rule to a group (admin)
    AddRule(GroupRuleArgs),
    /// Detach a rule from a group; the rule itself stays (admin)
    RemoveRule(GroupRuleArgs),
    /// Put a user in a group (admin)
    AddUser(GroupUserArgs),
    /// Take a user out of a group (admin)
    RemoveUser(GroupUserArgs),
    /// Who is in a group (admin)
    Users(GroupUsersArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a quota group (admin required).

Forgejo refuses the users of a group whatever none of its rules covers, and those
of a group without rules everything. So give it a rule on size:all before the
first user:

  fjo quota rules create small --bytes 1GiB --subject size:all
  fjo quota groups create free-tier --rule small
  fjo quota groups add-user free-tier ada")]
pub struct GroupCreateArgs {
    /// Group name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// An existing rule to attach; repeatable. Forgejo makes a rule without subjects of any other name
    #[arg(long, value_name = "RULE")]
    pub rule: Vec<String>,
}

#[derive(Debug, ClapArgs)]
pub struct GroupUsersArgs {
    /// Group name
    #[arg(value_name = "NAME")]
    pub name: String,

    // Taken and ignored: `admin quota group users` has always accepted it, and it only reads.
    /// Skip the confirmation
    #[arg(long, hide = true)]
    pub yes: bool,
}

#[derive(Debug, ClapArgs)]
pub struct GroupsListArgs {
    /// Every group on the instance, not just yours; needs admin
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, ClapArgs)]
pub struct GroupRuleArgs {
    /// Group name
    #[arg(value_name = "GROUP")]
    pub group: String,

    /// Rule name
    #[arg(value_name = "RULE")]
    pub rule: String,
}

#[derive(Debug, ClapArgs)]
pub struct GroupUserArgs {
    /// Group name
    #[arg(value_name = "GROUP")]
    pub group: String,

    /// User login; `@me` is you
    #[arg(value_name = "USER")]
    pub user: UserArg,
}

const DONE: FieldTable = FieldTable::REPORTS;

impl RulesCmd {
    fn fields(&self) -> FieldTable {
        if matches!(self, Self::Delete(_)) { DONE } else { RULE_FIELDS }
    }
}

impl GroupsCmd {
    fn fields(&self) -> FieldTable {
        match self {
            Self::Users(_) => USER_FIELDS,
            Self::List(_) | Self::View(_) | Self::Create(_) => GROUP_FIELDS,
            Self::Delete(_)
            | Self::AddRule(_)
            | Self::RemoveRule(_)
            | Self::AddUser(_)
            | Self::RemoveUser(_) => DONE,
        }
    }
}

impl AdminCmd {
    pub fn fields(&self) -> FieldTable {
        match self {
            Self::Rule(c) => c.fields(),
            Self::Group(c) => c.fields(),
        }
    }

    pub fn writes(&self) -> bool {
        !matches!(
            self,
            Self::Rule(RulesCmd::List(_) | RulesCmd::View(_))
                | Self::Group(GroupsCmd::List(_) | GroupsCmd::View(_) | GroupsCmd::Users(_))
        )
    }

    pub async fn run(&self, api: &Api, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
        match self {
            Self::Rule(c) => rules(api, globals, c, Lists::Instance, emit).await,
            Self::Group(c) => groups(api, globals, c, Lists::Instance, emit).await,
        }
    }
}

/// What a `list` without `--all` lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lists {
    /// What applies to the account asking.
    Own,
    /// Everything there is: `fjo admin quota`.
    Instance,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(
        globals,
        match &args.command {
            Cmd::Status(_) => INFO_FIELDS,
            Cmd::Rules(c) => c.fields(),
            Cmd::Groups(c) => c.fields(),
        },
    )?
    else {
        return Ok(());
    };
    // Deliberately never touches `rt.repo`: a quota belongs to an account, so this whole group
    // works from a home directory.
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = Api::new(rt.client().clone());
        match &args.command {
            Cmd::Status(a) => status(rt, &api, a, emit).await,
            Cmd::Rules(c) => rules(&api, globals, c, Lists::Own, emit).await,
            Cmd::Groups(c) => groups(&api, globals, c, Lists::Own, emit).await,
        }
    })
}

// ------------------------------------------------------------------------------------ status

async fn status(rt: &Runtime, api: &Api, args: &StatusArgs, emit: &mut Emit) -> Result<()> {
    let (who, info) = match (&args.org, &args.user) {
        (Some(org), _) => (org.clone(), api.org().get_quota(org).await.map_err(explain)?),
        (_, Some(user)) => {
            let user = user.resolve(api).await?;
            let info = api.admin().get_user_quota(&user).await.map_err(explain)?;
            (user, info)
        }
        _ => ("you".to_owned(), api.user().get_quota().await.map_err(explain)?),
    };

    if !emit.term().tty && !emit.machine() {
        verdict(&info).iter().for_each(|said| support::warn(said));
    }
    let host = rt.host().to_string();
    emit.one_text(&info, |term| render_status(term, &host, &who, &info))
}

/// The `status` view: the usage breakdown, then every rule with the usage it is measured against.
///
/// Written as a `String` rather than straight to a writer so it can be snapshotted — this is the
/// view the whole group exists for, and a regression in it is a regression in the answer to
/// "why did I get a 413".
pub(crate) fn render_status(term: &Term, host: &str, who: &str, info: &QuotaInfo) -> String {
    // `let _ =` throughout: `fmt::Write` on a `String` cannot fail.
    use std::fmt::Write as _;
    let used = info.used.as_ref().map(subject::Used::from).unwrap_or_default();
    let rows = rule_rows(info, used);
    let mut o = String::new();

    if !term.tty {
        // TSV: one row per rule, so `fjo quota status | awk -F'\t' '$4>90'` finds the rule that
        // is about to bite. The breakdown is not in the piped form — `--json` carries it, and a
        // stable column count matters more here than completeness.
        for r in &rows {
            let _ = writeln!(
                o,
                "{}\t{}\t{}\t{}\t{}",
                r.subjects.join(","),
                r.limit,
                r.used.map(|u| u.to_string()).unwrap_or_default(),
                r.percent.map(|p| format!("{p:.0}")).unwrap_or_default(),
                r.rule
            );
        }
        return o;
    }

    let _ = writeln!(o, "Quota for {who} on {host}");
    let _ = writeln!(o);
    let _ = writeln!(o, "used");
    for (label, bytes) in used.breakdown() {
        let _ = writeln!(o, "  {label:<24}{}", bytes::human(bytes));
    }
    let _ = writeln!(o, "  {:<24}{}", "total", bytes::human(used.all()));
    let _ = writeln!(o);
    let _ = writeln!(o, "  Quotas include Git data, LFS objects, packages, and release assets.");
    let _ = writeln!(o, "  Each rule is one limit on the sum of what is listed under SUBJECT.");
    let _ = writeln!(o);

    if info.groups.is_empty() {
        let _ = writeln!(
            o,
            "No quota group applies to {who}, so the instance's default limit does. No API route\n\
             tells what that is: it is unlimited unless [quota.default] TOTAL is set in app.ini."
        );
        return o;
    }
    let verdict = verdict(info);
    if rows.is_empty() {
        let _ = writeln!(o, "No rule of the quota groups of {who} has a subject.");
        let _ = writeln!(o, "{}", verdict.join("\n"));
        return o;
    }

    let _ = writeln!(o, "rules");
    let mut t = Table::new(term);
    t.headers(["RULE", "SUBJECT", "LIMIT", "USED", "USAGE"]);
    for r in &rows {
        t.row([
            dash(&r.rule),
            r.subjects.join(", "),
            bytes::human(r.limit),
            r.used.map(bytes::human).unwrap_or_else(|| "?".to_owned()),
            usage_cell(term, r),
        ]);
    }
    // Indented into this view rather than emitted as a list, because it is a detail
    // view that happens to contain a table — so no `Showing N of M` banner.
    o.push_str(&indent(&t.render_to_string(), "  "));

    // Named for an administrator only.
    let names = info.groups.iter().map(|g| g.name.as_str());
    let groups: Vec<&str> = names.filter(|name| !name.is_empty()).collect();
    if !groups.is_empty() {
        let _ = writeln!(o);
        let _ = writeln!(o, "groups  {}", groups.join(", "));
    }
    for said in verdict {
        let _ = writeln!(o);
        let _ = writeln!(o, "{said}");
    }
    o
}

/// What Forgejo refuses this account, and what only looks refused, a sentence or two for each.
/// Nothing for an account in no group: no route tells its limit.
fn verdict(info: &QuotaInfo) -> Vec<String> {
    if info.groups.is_empty() {
        return Vec::new();
    }
    let used = info.used.as_ref().map(subject::Used::from).unwrap_or_default();
    let subject::Verdict { uncovered, full, spared, unknown } =
        subject::Verdict::of(&info.groups, used);
    let full = full.map(|what| {
        format!(
            "Forgejo refuses this account what a rule has no room left for: {what}. Pushes and \
             uploads fail with \"Quota exceeded\" or HTTP 413. Unless the limit is 0, less usage \
             under SUBJECT makes room; an administrator can raise the limit."
        )
    });
    let uncovered = uncovered.map(|what| {
        format!(
            "Forgejo refuses this account what no rule of its quota groups covers: {what}. An \
             administrator can add a rule on size:all to one of the groups."
        )
    });
    let spared = spared.map(|what| {
        format!(
            "A rule has no room left, but another quota group of this account allows it all the \
             same: {what}. One group that does is enough."
        )
    });
    let unknown = unknown.map(|what| {
        format!(
            "A rule has a subject this fjo does not know, so it cannot tell whether Forgejo allows \
             this account: {what}."
        )
    });
    [full, uncovered, spared, unknown].into_iter().flatten().collect()
}

fn left_out<'a>(rules: impl IntoIterator<Item = &'a QuotaRuleInfo>) -> Option<String> {
    let subjects = rules.into_iter().flat_map(|r| &r.subjects).map(String::as_str);
    subject::refused(&subjects.collect::<Vec<_>>())
}

/// One rule, joined to the usage it is measured against.
#[derive(Debug)]
struct Row {
    rule: String,
    subjects: Vec<String>,
    limit: i64,
    /// `None` when a subject is one this build does not know: see [`subject::Used::counted_by`].
    used: Option<i64>,
    percent: Option<f64>,
}

/// The rules of all groups that cover something, each once and as one limit on the sum of its
/// subjects.
///
/// The same rule commonly arrives through two groups, and printing it twice makes a user think
/// they have two limits.
fn rule_rows(info: &QuotaInfo, used: subject::Used) -> Vec<Row> {
    let covering = own_rules(info).into_iter().filter(|rule| !rule.subjects.is_empty());
    covering
        .map(|rule| {
            let counted = used.counted_by(&rule);
            Row {
                used: counted,
                percent: counted.and_then(|u| size::percent(u, rule.limit)),
                rule: rule.name,
                subjects: rule.subjects,
                limit: rule.limit,
            }
        })
        .collect()
}

fn usage_cell(term: &Term, row: &Row) -> String {
    match (row.used, row.percent) {
        (None, _) => "?".to_owned(),
        (_, None) if row.limit == 0 => "nothing allowed".to_owned(),
        (_, None) => "unlimited".to_owned(),
        (Some(_), Some(pct)) => {
            let bar = size::bar(row.used.unwrap_or(0), row.limit, 10);
            if pct >= 100.0 {
                let over = if row.used > Some(row.limit) { "OVER" } else { "FULL" };
                crate::output::color::paint(
                    term,
                    anstyle::Style::new().fg_color(Some(anstyle::AnsiColor::Red.into())),
                    &format!("{bar} {over}"),
                )
            } else if pct >= 90.0 {
                crate::output::color::paint(
                    term,
                    anstyle::Style::new().fg_color(Some(anstyle::AnsiColor::Yellow.into())),
                    &bar,
                )
            } else {
                bar
            }
        }
    }
}

fn indent(text: &str, prefix: &str) -> String {
    text.lines().map(|l| format!("{prefix}{l}\n")).collect()
}

// ------------------------------------------------------------------------------------- rules

async fn rules(
    api: &Api,
    globals: &GlobalOpts,
    cmd: &RulesCmd,
    lists: Lists,
    emit: &mut Emit,
) -> Result<()> {
    match cmd {
        RulesCmd::List(a) => {
            let all = a.all || lists == Lists::Instance;
            let rules = if all {
                api.admin().list_quota_rules().await.map_err(explain)?
            } else {
                // Without admin there is no endpoint that lists rules — but a user's own quota
                // response embeds every rule that applies to them, which is the question
                // `rules list` is actually asking. Reading it from there means the common case
                // needs no admin token at all.
                let info = api.user().get_quota().await.map_err(explain)?;
                own_rules(&info)
            };
            let empty = if all {
                "No quota rules on this instance"
            } else {
                &format!(
                    "No quota rules apply to this account. {}",
                    admins_can("rules", support::Reach::of(globals))
                )
            };
            write_rules(emit, Window::whole(globals).of_whole(rules), empty, lists)
        }
        RulesCmd::View(a) => {
            let rule = api.admin().get_quota_rule(&a.name).await.map_err(explain)?;
            write_rules(emit, Window::ALL.of_whole(vec![rule]), "", lists)
        }
        RulesCmd::Create(a) => {
            warn_unknown_subjects(emit, &a.subject);
            let body = forgejo_model::CreateQuotaRuleOptions {
                limit: Some(a.limit.get()),
                name: Some(a.name.clone()),
                subjects: Some(a.subject.clone()),
            };
            let rule = api.admin().create_quota_rule(&body).await.map_err(explain)?;
            let reach = support::Reach::of(globals);
            emit.done(&created_rule(&reach, &rule));
            warn_of_rule(&reach, &rule);
            emit.one(&rule, |t| rule_detail(t, &rule))
        }
        RulesCmd::Edit(a) => {
            if a.limit.is_none() && a.subject.is_empty() {
                return Err(support::usage(format!(
                    "nothing to change on quota rule {}; give --bytes, --subject, or both",
                    a.name
                )));
            }
            warn_unknown_subjects(emit, &a.subject);
            // Only what was named: Forgejo leaves alone what is not in the body, and a zero sent
            // for "not given" would be a limit of nothing at all.
            let body = forgejo_model::EditQuotaRuleOptions {
                limit: a.limit.map(ByteLimit::get),
                subjects: (!a.subject.is_empty()).then(|| a.subject.clone()),
            };
            let rule = api.admin().edit_quota_rule(&a.name, &body).await.map_err(explain)?;
            emit.done(&format!(
                "Rule {} is now {} on {}",
                rule.name,
                limit_of(rule.limit),
                subjects_of(&rule)
            ));
            warn_of_rule(&support::Reach::of(globals), &rule);
            emit.one(&rule, |t| rule_detail(t, &rule))
        }
        RulesCmd::Delete(a) => {
            support::confirm(
                a.yes,
                support::Action::Question(&format!(
                    "Delete quota rule {:?}? Every group it is attached to loses that limit.",
                    a.name
                )),
            )?;
            // Read first: afterwards nothing says which groups had it. Failing to is no reason
            // not to delete, which has a better error of its own for what is not there.
            let groups = api.admin().list_quota_groups().await;
            api.admin().delete_quota_rule(&a.name).await.map_err(explain)?;
            emit.done(&format!("Deleted rule {}", a.name));
            match groups {
                Ok(groups) => {
                    for mut group in groups {
                        let had = group.rules.len();
                        group.rules.retain(|r| r.name != a.name);
                        if group.rules.len() < had {
                            warn_of_group(&support::Reach::of(globals), &group);
                        }
                    }
                }
                Err(e) => support::warn(&format!(
                    "could not check what the groups that had {} cover now: {e}",
                    a.name
                )),
            }
            Ok(())
        }
    }
}

/// Every rule that applies to the authenticated user, de-duplicated across groups.
fn own_rules(info: &QuotaInfo) -> Vec<QuotaRuleInfo> {
    let mut out: Vec<QuotaRuleInfo> = Vec::new();
    for group in &info.groups {
        for rule in &group.rules {
            // Rule names are only visible to admins, so an unnamed rule is compared on its
            // limit and subjects instead — otherwise every anonymous rule would look like the
            // same one and all but the first would vanish.
            if !out.iter().any(|r| r == rule) {
                out.push(rule.clone());
            }
        }
    }
    out
}

fn write_rules(
    emit: &mut Emit,
    rules: Fetched<QuotaRuleInfo>,
    empty: &str,
    lists: Lists,
) -> Result<()> {
    let shown = rules.counted("rules").when_empty(empty).window(rules.window);
    emit.list(&rules.items, shown, |t| fill_rules(t, &rules.items, lists))
}

/// Where every one of `what` on the instance is listed: by an admin, so not as the account this
/// run was told to act as.
fn admins_can(what: &str, reach: support::Reach<'_>) -> String {
    let all = reach.for_another(&format!("quota {what} list --all"));
    format!("Admins can list all {what} with `{all}`.")
}

/// The `rules list` table.
///
/// A rule's `name` is admin-only in the API, so a non-admin sees `-` in that column. Said in the
/// column rather than in a footnote: an empty cell reads as a bug.
///
/// Here and in the other two tables, `fjo quota` and `fjo admin quota` each keep the columns that
/// scripts read from them when they were separate code.
fn fill_rules(t: &mut Table, rules: &[QuotaRuleInfo], lists: Lists) {
    t.headers(["NAME", "LIMIT", "SUBJECTS"]);
    let comma = if lists == Lists::Instance { "," } else { ", " };
    for r in rules {
        t.row([dash(&r.name), limit_of(r.limit), r.subjects.join(comma)]);
    }
}

fn rule_detail(t: &mut Table, r: &QuotaRuleInfo) {
    t.row(["rule".to_owned(), r.name.clone()]);
    t.row(["limit".to_owned(), limit_of(r.limit)]);
    t.row(["limit_bytes".to_owned(), r.limit.to_string()]);
    t.row(["subjects".to_owned(), r.subjects.join(", ")]);
}

fn group_detail(t: &mut Table, g: &QuotaGroup) {
    t.row(["group".to_owned(), g.name.clone()]);
    for r in &g.rules {
        t.row([format!("rule.{}", r.name), limit_of(r.limit)]);
    }
}

/// A rule's limit, spelling out the one an administrator sets by mistake.
fn limit_of(limit: i64) -> String {
    match limit {
        0 => "0 (nothing may be stored)".to_owned(),
        n => bytes::human(n),
    }
}

fn subjects_of(rule: &QuotaRuleInfo) -> String {
    if rule.subjects.is_empty() { "nothing".to_owned() } else { rule.subjects.join(", ") }
}

/// Warn — never refuse — about a subject this build does not recognise.
///
/// A newer Forgejo may know subjects this build's vocabulary does not, and refusing one would
/// make `fjo` the reason an admin cannot configure their own instance. A typo is far more likely
/// though, so it is worth saying out loud.
fn warn_unknown_subjects(emit: &Emit, subjects: &[String]) {
    for s in subjects {
        if !subject::is_known(s) {
            emit.done(&format!(
                "note: {s:?} is not a subject this build knows; sending it anyway. \
                     `fjo quota --help` lists the ones it does."
            ));
        }
    }
}

// ------------------------------------------------------------------------------------ groups

async fn groups(
    api: &Api,
    globals: &GlobalOpts,
    cmd: &GroupsCmd,
    lists: Lists,
    emit: &mut Emit,
) -> Result<()> {
    match cmd {
        GroupsCmd::List(a) => {
            let all = a.all || lists == Lists::Instance;
            let groups = if all {
                api.admin().list_quota_groups().await.map_err(explain)?
            } else {
                api.user().get_quota().await.map_err(explain)?.groups
            };
            let empty = if all {
                "No quota groups on this instance"
            } else {
                &format!(
                    "This account has no quota groups. {}",
                    admins_can("groups", support::Reach::of(globals))
                )
            };
            write_groups(emit, Window::whole(globals).of_whole(groups), empty, lists)
        }
        GroupsCmd::View(a) => {
            let group = api.admin().get_quota_group(&a.name).await.map_err(explain)?;
            write_groups(emit, Window::ALL.of_whole(vec![group]), "", lists)
        }
        GroupsCmd::Create(a) => {
            let body = forgejo_model::CreateQuotaGroupOptions {
                name: Some(a.name.clone()),
                // By name only: Forgejo ignores the rest for a rule that exists, and creates one
                // that does not with exactly this.
                rules: Some(
                    a.rule
                        .iter()
                        .map(|name| forgejo_model::CreateQuotaRuleOptions {
                            limit: Some(0),
                            name: Some(name.clone()),
                            subjects: Some(Vec::new()),
                        })
                        .collect(),
                ),
            };
            let group = api.admin().create_quota_group(&body).await.map_err(explain)?;
            let reach = support::Reach::of(globals);
            emit.done(&created_group(&reach, &group));
            // A name in --rule that no rule had: Forgejo made one that covers nothing.
            for rule in group.rules.iter().filter(|r| r.subjects.is_empty()) {
                support::warn(&no_subjects(&reach, &rule.name));
            }
            warn_of_group(&reach, &group);
            emit.one(&group, |t| group_detail(t, &group))
        }
        GroupsCmd::Delete(a) => {
            support::confirm(
                a.yes,
                support::Action::Question(&format!(
                    "Delete quota group {:?}? Its members lose the limits it carried.",
                    a.name
                )),
            )?;
            api.admin().delete_quota_group(&a.name).await.map_err(explain)?;
            emit.done(&format!("Deleted group {}", a.name));
            Ok(())
        }
        GroupsCmd::AddRule(a) => {
            api.admin().add_rule_to_quota_group(&a.group, &a.rule).await.map_err(explain)?;
            emit.done(&format!("{} now applies to group {}", a.rule, a.group));
            warn_of_group_now(api, &support::Reach::of(globals), &a.group).await;
            Ok(())
        }
        GroupsCmd::RemoveRule(a) => {
            api.admin().remove_rule_from_quota_group(&a.group, &a.rule).await.map_err(explain)?;
            emit.done(&format!("{} no longer applies to group {}", a.rule, a.group));
            warn_of_group_now(api, &support::Reach::of(globals), &a.group).await;
            Ok(())
        }
        GroupsCmd::AddUser(a) => {
            let user = a.user.resolve(api).await?;
            let group = api.admin().get_quota_group(&a.group).await.map_err(explain)?;
            warn_of_group(&support::Reach::of(globals), &group);
            api.admin().add_user_to_quota_group(&a.group, &user).await.map_err(explain)?;
            emit.done(&format!("{user} is now in group {}", a.group));
            Ok(())
        }
        GroupsCmd::RemoveUser(a) => {
            let user = a.user.resolve(api).await?;
            api.admin().remove_user_from_quota_group(&a.group, &user).await.map_err(explain)?;
            emit.done(&format!("{user} is no longer in group {}", a.group));
            Ok(())
        }
        GroupsCmd::Users(a) => {
            let users = api.admin().list_users_in_quota_group(&a.name).await.map_err(explain)?;
            let users = Window::whole(globals).of_whole(users);
            let shown = users
                .counted("users")
                .when_empty(format!("Nobody is in group {}", a.name))
                .window(users.window);
            emit.list(&users.items, shown, |t| {
                let row = |login: &str, name: String, email: String| match lists {
                    Lists::Own => [login.to_owned(), name, email],
                    Lists::Instance => [login.to_owned(), email, name],
                };
                t.headers(row("LOGIN", "NAME".to_owned(), "EMAIL".to_owned()));
                for u in &users.items {
                    t.row(row(&u.login, dash(&u.full_name), dash(&u.email)));
                }
            })
        }
    }
}

fn write_groups(
    emit: &mut Emit,
    groups: Fetched<QuotaGroup>,
    empty: &str,
    lists: Lists,
) -> Result<()> {
    let shown = groups.counted("groups").when_empty(empty).window(groups.window);
    emit.list(&groups.items, shown, |t| fill_groups(t, &groups.items, lists))
}

/// The `groups list` table.
///
/// For an administrator the names and the limits of the rules. Else both a count and the limits themselves: the count is what you scan, the limits are what you
/// needed to know, and a group of three `unlimited` rules is a materially different thing from a
/// group of three real ones. A rule's name is there for an administrator only.
fn fill_groups(t: &mut Table, groups: &[QuotaGroup], lists: Lists) {
    if lists == Lists::Instance {
        t.headers(["GROUP", "RULES", "LIMITS"]);
        for g in groups {
            let each = |of: fn(&QuotaRuleInfo) -> String| {
                g.rules.iter().map(of).collect::<Vec<_>>().join(",")
            };
            t.row([g.name.clone(), each(|r| r.name.clone()), each(|r| limit_of(r.limit))]);
        }
        return;
    }
    t.headers(["NAME", "RULES", "LIMITS"]);
    for g in groups {
        t.row([
            g.name.clone(),
            g.rules.len().to_string(),
            g.rules
                .iter()
                .map(|r| {
                    let named = if r.name.is_empty() { "" } else { ": " };
                    format!(
                        "{}{named}{} on {}",
                        r.name,
                        bytes::human(r.limit),
                        r.subjects.join("+")
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
        ]);
    }
}

// ------------------------------------------------------------------------------------ errors

/// A failure of any quota endpoint, `fjo quota`'s and `fjo admin quota`'s, with what it does not
/// say of itself.
///
/// `[quota] ENABLED = false` is Forgejo's default, and with it the routes are not there and answer
/// 404. So does a rule, a group or an account that does not exist, which the headline names; only
/// the server's administrator can tell the two apart. A hint, so the error keeps its kind and its
/// exit code.
pub(crate) fn explain(e: Error) -> Error {
    const OFF: &str = "quotas are off by default, and then every quota endpoint answers this. They \
                       need [quota] ENABLED = true in the server's app.ini and a restart.";
    let path = e.ctx.path.as_deref();
    if matches!(*e.kind, ErrorKind::Forbidden { .. }) && path.is_none_or(|p| p.contains("/admin/"))
    {
        let command = |words| {
            let host = crate::session::instance();
            forgejo_core::error::render::command(words, host.as_ref().map(|h| h.as_str()), None)
        };
        return e.with_hint(format!(
            "that quota endpoint is administrator-only. Without admin you can still see what \
             applies to you: `{}`, `{}`, `{}`.",
            command("quota status"),
            command("quota rules list"),
            command("quota groups list")
        ));
    }
    if !e.is_not_found() {
        return e;
    }
    // A rule or an account in a group: Forgejo looks the group up first, with the same answer.
    let group = path
        .unwrap_or_default()
        .split_once("/quota/groups/")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(group, _)| forgejo_core::http::encode::path_as_routed(group));
    // Read for the names it holds, once it is known to be one of these.
    let hint = match (&*e.kind, group) {
        // allow(not-found-match): the names are in the variant only
        (ErrorKind::ResourceNotFound { kind, id, .. }, Some(group)) if *id != group => {
            format!("either the {kind} {id} or the quota group {group} does not exist. Or {OFF}")
        }
        // allow(not-found-match): as above
        (ErrorKind::ResourceNotFound { kind, id, .. }, _) => {
            format!("{OFF} If they are on, there is no {kind} {id}.")
        }
        _ => OFF.to_owned(),
    };
    e.with_hint(hint)
}

/// A JSON summary of one account's quota, for tests and for future reuse.
///
/// Not wired into `--json` — that emits the API's own `QuotaInfo` document, per
/// `docs/output.md` — but the row computation is worth exercising without a terminal.
#[cfg(test)]
fn summary(info: &QuotaInfo) -> serde_json::Value {
    let used = info.used.as_ref().map(subject::Used::from).unwrap_or_default();
    serde_json::json!({
        "total_used": used.all(),
        "rules": rule_rows(info, used)
            .iter()
            .map(|r| serde_json::json!({
                "rule": r.rule,
                "subjects": r.subjects,
                "limit": r.limit,
                "used": r.used,
            }))
            .collect::<Vec<_>>(),
    })
}

fn created_rule(reach: &support::Reach<'_>, rule: &QuotaRuleInfo) -> String {
    format!(
        "Created rule {} ({} on {}). Attach it to a group with `{}`.",
        rule.name,
        limit_of(rule.limit),
        subjects_of(rule),
        reach.command("quota groups add-rule").operand("GROUP").operand(&rule.name)
    )
}

/// Warn of what a group with no other rule than this one refuses its users.
fn warn_of_rule(reach: &support::Reach<'_>, rule: &QuotaRuleInfo) {
    if rule.subjects.is_empty() {
        support::warn(&no_subjects(reach, &rule.name));
    } else if let Some(what) = left_out([rule]) {
        support::warn(&format!(
            "a group with no rule but {} refuses its users {what}: Forgejo allows them only what \
             a rule covers. Give the group a rule on size:all as well, which `{}` makes",
            rule.name,
            rest(reach)
        ));
    }
}

/// The rule that leaves everything to the others of its group.
fn rest(reach: &support::Reach<'_>) -> forgejo_core::error::render::Command {
    let create = reach.command("quota rules create").operand("NAME");
    create.flag_value("--bytes", "unlimited").flag_value("--subject", "size:all")
}

fn no_subjects(reach: &support::Reach<'_>, rule: &str) -> String {
    format!(
        "rule {rule} covers no subject, so it allows nothing: a group with no other rule refuses \
         its users every push and upload. Set what it covers with `{}`",
        reach.command("quota rules edit").operand(rule).flag_value("--subject", "size:all")
    )
}

fn warn_of_group(reach: &support::Reach<'_>, group: &QuotaGroup) {
    let Some(what) = left_out(&group.rules) else { return };
    support::warn(&format!(
        "Forgejo refuses the users of group {} {what}, because none of its rules covers that, \
         unless another of their groups allows it. `{}` makes a rule for all storage, and `{}` \
         attaches it",
        group.name,
        rest(reach),
        reach.command("quota groups add-rule").operand(&group.name).operand("NAME")
    ));
}

/// [`warn_of_group`] after a change to the group, which has been made whatever comes of this.
async fn warn_of_group_now(api: &Api, reach: &support::Reach<'_>, group: &str) {
    match api.admin().get_quota_group(group).await {
        Ok(group) => warn_of_group(reach, &group),
        Err(e) => support::warn(&format!("could not check what the rules of {group} cover: {e}")),
    }
}

fn created_group(reach: &support::Reach<'_>, group: &QuotaGroup) -> String {
    let add = reach.command("quota groups add-user").operand(&group.name).operand("USER");
    format!("Created group {}. Put a user in it with `{add}`.", group.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing as t;
    use crate::cmd::support::testing::example as testing;
    use forgejo_core::http::transport::{Canned, FakeTransport};
    use forgejo_model::{QuotaUsed, QuotaUsedSize, QuotaUsedSizeGit, QuotaUsedSizeRepos};
    use std::sync::Arc;

    /// One instance's response, as Forgejo actually shapes it: the usage tree's *leaves* under
    /// `used.size`, and rules that name *aggregates*. The mismatch is the whole reason
    /// `subject::Used` exists.
    const QUOTA: &str = r#"{
      "groups":[{"name":"default","rules":[
        {"name":"small","limit":1073741824,"subjects":["size:all"]},
        {"name":"no-lfs","limit":0,"subjects":["size:git:lfs"]},
        {"name":"exempt","limit":-1,"subjects":["size:assets:artifacts"]}
      ]}],
      "used":{"size":{
        "repos":{"public":524288000,"private":0},
        "git":{"LFS":104857600},
        "assets":{"artifacts":1048576,
                  "attachments":{"issues":2048,"releases":4096},
                  "packages":{"all":209715200}}
      }}
    }"#;

    /// Bug this prevents: a next step that names another group, or two, as printed.
    #[test]
    fn the_next_step_after_creating_is_one_word_for_the_name() {
        let globals = GlobalOpts::default();
        let reach = || support::Reach::of(&globals);
        assert!(no_subjects(&reach(), "no lfs").contains("edit 'no lfs' --subject size:all`"));
        let rule =
            serde_json::from_str(r#"{"name":"no lfs","limit":0,"subjects":["size:all"]}"#).unwrap();
        assert!(created_rule(&reach(), &rule).contains("add-rule GROUP 'no lfs'`"));
        let group = serde_json::from_str(r#"{"name":"free tier","rules":[]}"#).unwrap();
        assert!(created_group(&reach(), &group).contains("add-user 'free tier' USER`"));
    }

    fn quota() -> QuotaInfo {
        serde_json::from_str(QUOTA).expect("the fixture is valid QuotaInfo JSON")
    }

    fn info() -> QuotaInfo {
        QuotaInfo {
            groups: vec![
                QuotaGroup {
                    name: "default".to_owned(),
                    rules: vec![QuotaRuleInfo {
                        limit: 1_024,
                        name: "small".to_owned(),
                        subjects: vec!["size:all".to_owned(), "size:git:lfs".to_owned()],
                    }],
                },
                // The same rule arriving through a second group, which is the normal shape once
                // an admin has more than one group.
                QuotaGroup {
                    name: "extra".to_owned(),
                    rules: vec![QuotaRuleInfo {
                        limit: 1_024,
                        name: "small".to_owned(),
                        subjects: vec!["size:all".to_owned(), "size:git:lfs".to_owned()],
                    }],
                },
            ],
            used: Some(QuotaUsed {
                size: Some(QuotaUsedSize {
                    repos: Some(QuotaUsedSizeRepos { public: 512, private: 0 }),
                    git: Some(QuotaUsedSizeGit { lfs: 1_024 }),
                    assets: None,
                }),
            }),
        }
    }

    /// Bug this prevents: the same rule reaching a user through two groups and being reported as
    /// two independent limits, so `fjo quota status` shows one 1 KiB quota twice and the reader
    /// concludes something is doubly restricted.
    #[test]
    fn a_rule_reached_through_two_groups_is_reported_once() {
        let rows = rule_rows(&info(), subject::Used::from(info().used.as_ref().unwrap()));
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].subjects, ["size:all", "size:git:lfs"]);

        // Without names, which only an administrator is shown, two rules are told apart by the
        // rest of them.
        let mut unnamed = info();
        unnamed.groups.iter_mut().flat_map(|g| &mut g.rules).for_each(|r| r.name.clear());
        unnamed.groups[1].rules[0].limit = 2_048;
        assert_eq!(rule_rows(&unnamed, subject::Used::default()).len(), 2);
    }

    /// Bug this prevents: comparing a `size:all` limit against the repository size alone, or the
    /// limit of a rule on several subjects against each of them. Here 512 bytes of repository and
    /// 1024 of LFS are 1536 for `size:all`, and Forgejo adds the 1024 of `size:git:lfs`.
    #[test]
    fn usage_is_summed_across_categories_so_over_quota_is_visible() {
        let i = info();
        let used = subject::Used::from(i.used.as_ref().unwrap());
        let rows = rule_rows(&i, used);
        assert_eq!(rows[0].used, Some(2_560));
        assert!(rows[0].percent.unwrap() > 100.0, "{:?}", rows[0].percent);
    }

    /// Bug this prevents: an account told that it is over its quota when another of its groups
    /// allows it all, or that it has room at the limit, where Forgejo refuses already.
    #[test]
    fn the_status_says_what_forgejo_decides_and_not_what_one_rule_does() {
        let with = |groups: &str| -> QuotaInfo {
            let used = r#"{"size":{"repos":{"public":60},"assets":{"packages":{"all":40}}}}"#;
            serde_json::from_str(&format!(r#"{{"used":{used},"groups":[{groups}]}}"#)).unwrap()
        };
        let sum = |limit: i64| {
            format!(
                r#"{{"rules":[{{"limit":{limit},"subjects":["size:git:all","size:assets:all"]}}]}}"#
            )
        };
        let render = |groups: &str| render_status(&testing::term(), "h", "ada", &with(groups));
        let full = render(&sum(100));
        assert!(full.contains("[##########] 100% FULL"), "{full}");
        assert!(full.contains("no room left for: everything that takes storage"), "{full}");
        insta::assert_snapshot!("quota_status_full", full);
        assert!(!render(&sum(101)).contains("refuses"));

        let two = format!(r#"{},{{"rules":[{{"limit":-1,"subjects":["size:all"]}}]}}"#, sum(99));
        let spared = render(&two);
        assert!(spared.contains("OVER"), "{spared}");
        assert!(!spared.contains("refuses"), "{spared}");
        assert!(spared.contains("another quota group of this account allows it"), "{spared}");

        let body = serde_json::to_string(&with(&sum(100))).unwrap();
        let fake = t::on(t::transport(), "GET", "/api/v1/user/quota", Canned::json(200, body));
        let said = t::run_both(&["quota", "status"], &Arc::new(fake), t::checkout);
        assert_eq!(said.out, "size:git:all,size:assets:all\t100\t100\t100\t\n");
        assert!(said.err.contains("no room left for: everything"), "{}", said.err);
    }

    /// Bug this prevents: `status` reaching for the wrong endpoint. Three accounts, three paths,
    /// and the admin one is the only way to read someone else's — asking `/user/quota` with
    /// `--user bob` would silently report your own numbers under bob's name.
    #[tokio::test]
    async fn each_account_kind_has_its_own_endpoint() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(testing::method("GET"), "/api/v1/user/quota", Canned::json(200, QUOTA))
                .on(testing::method("GET"), "/api/v1/orgs/acme/quota", Canned::json(200, QUOTA))
                .on(
                    testing::method("GET"),
                    "/api/v1/admin/users/bob/quota",
                    Canned::json(200, QUOTA),
                )
                .fallback(Canned::json(404, r#"{"message":"no"}"#)),
        );
        let api = testing::api(fake.clone());
        api.user().get_quota().await.unwrap();
        api.org().get_quota("acme").await.unwrap();
        api.admin().get_user_quota("bob").await.unwrap();
        for path in
            ["/api/v1/user/quota", "/api/v1/orgs/acme/quota", "/api/v1/admin/users/bob/quota"]
        {
            assert_eq!(fake.calls_to(&testing::method("GET"), path).len(), 1, "{path}");
        }
        // None of them takes a repository, which is why this group works outside a checkout.
        assert!(fake.calls().iter().all(|c| !c.path.contains("/repos/")));
    }

    /// The view that answers "why did I get a 413", both ways. The `size:all` row is over its
    /// limit *because* of LFS and packages, which no single leaf of the response would show.
    #[test]
    fn the_status_view_renders_the_same_data_two_ways() {
        insta::assert_snapshot!(
            "quota_status_human",
            render_status(&testing::term(), "git.example.org", "you", &quota())
        );
        insta::assert_snapshot!(
            "quota_status_piped",
            render_status(&Term::piped(), "git.example.org", "you", &quota())
        );
    }

    /// Bug this prevents: an account in no group told it has no limit. The instance may have a
    /// default one, which the answer does not have.
    #[test]
    fn an_account_in_no_group_has_the_default_limit() {
        let out = render_status(&testing::term(), "localhost:3000", "you", &QuotaInfo::default());
        assert!(out.contains("[quota.default] TOTAL"), "{out}");
        insta::assert_snapshot!("quota_status_no_groups", out);
    }

    /// Bug this prevents: "no applicable limits" for an account whose group has no rules, which
    /// Forgejo refuses every push.
    #[test]
    fn what_no_rule_covers_is_shown_as_refused() {
        let in_groups = |rules: &str| -> QuotaInfo {
            serde_json::from_str(&format!(r#"{{"groups":[{{"rules":[{rules}]}}]}}"#)).unwrap()
        };
        let render = |rules| render_status(&testing::term(), "h", "ada", &in_groups(rules));
        for none in ["", r#"{"limit":-1,"subjects":[]}"#] {
            let out = render(none);
            assert!(out.contains("covers: everything that takes storage"), "{out}");
            assert!(!out.contains("unlimited"), "{out}");
        }
        let lfs = r#"{"limit":0,"subjects":["size:git:lfs"]}"#;
        insta::assert_snapshot!("quota_status_refused", render(lfs));
        assert!(!render(r#"{"limit":-1,"subjects":["size:all"]}"#).contains("refuses"));

        let narrow = format!(r#"{{"groups":[{{"rules":[{lfs}]}}]}}"#);
        let narrow = t::on(t::transport(), "GET", "/api/v1/user/quota", Canned::json(200, narrow));
        let narrow = Arc::new(narrow);
        let said = t::run_both(&["quota", "status"], &narrow, t::checkout);
        assert_eq!(said.out, "size:git:lfs\t0\t0\t\t\n");
        assert!(said.err.contains("covers: pushes and new repositories, merges"), "{}", said.err);
        let said = t::run_both(&["quota", "status", "--json", "groups"], &narrow, t::checkout);
        assert_eq!(said.err, "");
    }

    #[test]
    fn the_rules_and_groups_tables_render() {
        let info = quota();
        let shown = |write: &dyn Fn(&mut Emit) -> Result<()>| {
            testing::emitted(
                &GlobalOpts::default(),
                FieldTable::REPORTS,
                &testing::term(),
                |e: &mut Emit| write(e),
            )
        };
        let whole = Window::ALL;
        insta::assert_snapshot!(
            "quota_rules_human",
            shown(&|e| write_rules(e, whole.of_whole(own_rules(&info)), "", Lists::Own))
        );
        insta::assert_snapshot!(
            "quota_groups_human",
            shown(&|e| write_groups(e, whole.of_whole(info.groups.clone()), "", Lists::Own))
        );
    }

    #[test]
    fn the_json_output_uses_the_apis_own_field_names() {
        insta::assert_snapshot!(
            "quota_rules_json",
            testing::as_json(RULE_FIELDS, "name,limit,subjects", &own_rules(&quota()))
        );
        insta::assert_snapshot!(
            "quota_status_json",
            testing::as_json(INFO_FIELDS, "groups,used", &quota())
        );
    }

    #[test]
    fn the_summary_document_carries_every_rule_and_its_usage() {
        insta::assert_json_snapshot!(summary(&info()));
    }

    /// Bug this prevents: a 404 from an instance with quotas switched off being reported as "not
    /// found", which reads as a mistyped username. Quotas are off by default, so this is the
    /// *common* case, not an edge one.
    #[test]
    fn a_404_blames_the_feature_switch_rather_than_the_account() {
        let e = explain(Error::new(ErrorKind::RouteNotFound {
            method: "GET".to_owned(),
            path: "/user/quota".to_owned(),
            instance: None,
        }));
        assert_eq!(e.exit_code(), 5, "the hint must not change what kind of failure it is");
        let msg = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(msg.contains("off by default"), "{msg}");
        assert!(msg.contains("[quota] ENABLED"), "{msg}");
    }

    /// Bug this prevents: an account with no rules told that an admin can list them all with a
    /// command that carries this account's own `--login` and `--sudo`, which is refused.
    #[test]
    fn what_an_admin_can_list_is_not_asked_for_as_this_account() {
        let globals = GlobalOpts {
            host: Some("git.example.org".into()),
            login: Some("bot".into()),
            sudo: Some("bob".into()),
            ..GlobalOpts::default()
        };
        let said = admins_can("rules", support::Reach::of(&globals));
        assert_eq!(
            said,
            "Admins can list all rules with `fjo quota rules list --all --host git.example.org`."
        );
    }

    /// A 403 on an admin-only quota endpoint must name the three commands that do work without
    /// admin, rather than just refusing.
    #[test]
    fn an_admin_only_refusal_names_the_non_admin_alternatives() {
        let e =
            explain(Error::new(ErrorKind::Forbidden { server_message: "admin only".to_owned() }));
        assert_eq!(e.exit_code(), 1);
        let msg = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(msg.contains("fjo quota status"), "{msg}");
        assert!(msg.contains("rules list"), "{msg}");
    }

    const RULE: &str = r#"{"name":"tight","limit":1024,"subjects":["size:git:lfs"]}"#;
    const GROUP: &str = r#"{"name":"small","rules":[
        {"name":"tight","limit":1024,"subjects":["size:git:lfs"]}]}"#;

    fn admin_routes() -> Arc<FakeTransport> {
        let users =
            r#"[{"id":5,"login":"ada","full_name":"Ada L","email":"ada@forge.test"}]"#.to_owned();
        let rules = r#"[{"name":"tight","limit":1024,"subjects":["size:git:lfs","size:assets:all"]},
            {"name":"none","limit":0}]"#;
        let groups = r#"[{"name":"small","rules":[
            {"name":"tight","limit":1024,"subjects":["size:git:lfs"]},
            {"name":"none","limit":-1,"subjects":["size:all"]}]},{"name":"empty","rules":[]}]"#;
        let routes: &[(&str, &str, u16, String)] = &[
            ("GET", "rules", 200, rules.to_owned()),
            ("POST", "rules", 201, RULE.to_owned()),
            ("GET", "rules/tight", 200, RULE.to_owned()),
            ("PATCH", "rules/tight", 200, RULE.to_owned()),
            ("DELETE", "rules/tight", 204, String::new()),
            ("GET", "groups", 200, groups.to_owned()),
            ("POST", "groups", 201, GROUP.to_owned()),
            ("GET", "groups/small", 200, GROUP.to_owned()),
            ("DELETE", "groups/small", 204, String::new()),
            ("GET", "groups/small/users", 200, users),
            ("PUT", "groups/small/rules/tight", 204, String::new()),
            ("DELETE", "groups/small/rules/tight", 204, String::new()),
            ("PUT", "groups/small/users/ada", 204, String::new()),
            ("DELETE", "groups/small/users/ada", 204, String::new()),
        ];
        Arc::new(routes.iter().fold(t::transport(), |fake, (method, path, status, body)| {
            let reply =
                if body.is_empty() { t::empty() } else { Canned::json(*status, body.as_str()) };
            t::on(fake, method, &format!("/api/v1/admin/quota/{path}"), reply)
        }))
    }

    /// What `fjo admin quota` sent and printed when piped while it was code of its own, taken from
    /// a build of that code against these same answers.
    const ADMIN_LINES: &[(&str, &str, &str)] = &[
        (
            "rule list",
            "GET rules ",
            "tight\t1.0 KiB\tsize:git:lfs,size:assets:all\nnone\t0 (nothing may be stored)\t\n",
        ),
        (
            "rule list --json name,limit",
            "GET rules ",
            "[{\"name\":\"tight\",\"limit\":1024},{\"name\":\"none\",\"limit\":0}]\n",
        ),
        ("rule list --limit 1 --page 2", "GET rules ", "none\t0 (nothing may be stored)\t\n"),
        (
            "rule create tight --bytes 1024",
            r#"POST rules {"limit":1024,"name":"tight","subjects":[]}"#,
            RULE_ROWS,
        ),
        (
            "rule create tight --bytes unlimited --subject size:git:lfs --jq .name",
            r#"POST rules {"limit":-1,"name":"tight","subjects":["size:git:lfs"]}"#,
            "tight\n",
        ),
        ("rule edit tight --bytes 1KiB", r#"PATCH rules/tight {"limit":1024}"#, RULE_ROWS),
        (
            "rule edit tight --bytes 0 --subject size:git:lfs --json name",
            r#"PATCH rules/tight {"limit":0,"subjects":["size:git:lfs"]}"#,
            "{\"name\":\"tight\"}\n",
        ),
        ("rule delete tight --yes", "DELETE rules/tight ", ""),
        ("group list", "GET groups ", "small\ttight,none\t1.0 KiB,unlimited\nempty\t\t\n"),
        ("group list --csv name", "GET groups ", "name\nsmall\nempty\n"),
        (
            "group create small",
            r#"POST groups {"name":"small","rules":[]}"#,
            "group\tsmall\nrule.tight\t1.0 KiB\n",
        ),
        (
            "group create small --rule tight --json name",
            r#"POST groups {"name":"small","rules":[{"limit":0,"name":"tight","subjects":[]}]}"#,
            "{\"name\":\"small\"}\n",
        ),
        ("group delete small --yes", "DELETE groups/small ", ""),
        ("group users small", "GET groups/small/users ", "ada\tada@forge.test\n"),
        ("group users small --yes", "GET groups/small/users ", "ada\tada@forge.test\n"),
        ("group users small --json login", "GET groups/small/users ", "[{\"login\":\"ada\"}]\n"),
        ("group add-rule small tight", "PUT groups/small/rules/tight ", ""),
        ("group remove-rule small tight", "DELETE groups/small/rules/tight ", ""),
        ("group add-user small ada", "PUT groups/small/users/ada ", ""),
        ("group remove-user small ada", "DELETE groups/small/users/ada ", ""),
    ];
    const RULE_ROWS: &str =
        "rule\ttight\nlimit\t1.0 KiB\nlimit_bytes\t1024\nsubjects\tsize:git:lfs\n";

    /// The same for the lists of `fjo quota`, whose writes printed nothing when piped.
    const QUOTA_LISTS: &[(&str, &str, &str)] = &[
        (
            "rules list --all",
            "GET rules ",
            "tight\t1.0 KiB\tsize:git:lfs, size:assets:all\nnone\t0 (nothing may be stored)\t\n",
        ),
        ("rules view tight", "GET rules/tight ", "tight\t1.0 KiB\tsize:git:lfs\n"),
        ("groups users small", "GET groups/small/users ", "ada\tAda L\tada@forge.test\n"),
    ];

    /// The writes sent, or the reads of a line that writes nothing; what was printed; the result.
    fn ran(argv: &str) -> (Vec<String>, t::Said) {
        let fake = admin_routes();
        let said = t::run_both(&argv.split(' ').collect::<Vec<_>>(), &fake, t::checkout);
        let wrote = fake.calls().iter().any(|c| c.method != "GET");
        let sent = fake.calls().into_iter().filter(|c| !wrote || c.method != "GET").map(|c| {
            let path = c.path.trim_start_matches("/api/v1/admin/quota/");
            format!("{} {path} {}", c.method, c.body_str())
        });
        (sent.collect(), said)
    }

    /// Bug this prevents: a script that reads the piped output of an older command line finding
    /// another column where the one it reads was.
    #[test]
    fn every_earlier_command_line_sends_and_prints_what_it_did() {
        let check = |line: &str, sent: &str, out: &str| {
            let (now, said) = ran(line);
            said.result.unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(now, [sent], "{line}");
            // `admin quota group users` has the name after the columns it had.
            let had = said.out.replace("\tada@forge.test\tAda L\n", "\tada@forge.test\n");
            assert_eq!(had, out, "{line}");
        };
        for (line, sent, out) in ADMIN_LINES {
            check(&format!("admin quota {line}"), sent, out);
            let (noun, rest) = line.split_once(' ').unwrap();
            check(&format!("admin quota {noun}s {rest}"), sent, out);
        }
        for (line, sent, out) in QUOTA_LISTS {
            check(&format!("quota {line}"), sent, out);
            check(&format!("quota {}", line.replacen("s ", " ", 1)), sent, out);
        }
        let (_, said) = ran("quota groups list --all");
        assert!(said.out.starts_with("small\t2\ttight: 1.0 KiB on size:git:lfs; "), "{}", said.out);
        for refused in [
            "admin quota rule edit tight",
            "admin quota rule delete tight",
            "admin quota group delete small",
        ] {
            let (sent, said) = ran(refused);
            assert!(sent.is_empty(), "{sent:?}");
            assert_eq!(said.result.unwrap_err().exit_code(), 2, "{refused}");
        }
    }

    /// Bug this prevents: a rule without subjects made by somebody who forgot `--subject`.
    #[test]
    fn a_rule_without_a_subject_is_only_made_by_the_command_that_always_took_it() {
        for (line, taken) in [
            ("fjo quota rules create tight --bytes 1", false),
            ("fjo quota rule create tight --bytes 1", false),
            ("fjo quota rules create tight --bytes 1 --subject size:all", true),
            ("fjo admin quota rule create tight --bytes 1", true),
            ("fjo quota rules edit tight --bytes 1", true),
        ] {
            let parsed = crate::cli::command().try_get_matches_from(line.split(' '));
            assert_eq!(parsed.is_ok(), taken, "{line}");
        }
    }

    /// Bug this prevents: a group that refuses its users every push, made or added to without a
    /// word, or with the opposite: "limits nothing". Said off a terminal as well.
    #[test]
    fn what_a_rule_or_a_group_refuses_is_said_wherever_it_is_made() {
        let narrow = "refuses its users pushes and new repositories, merges, issue attachments";
        let group = "refuses the users of group small pushes and new repositories, merges, issue";
        for (line, says) in [
            ("admin quota rule create tight --bytes 1", narrow),
            ("quota rules create tight --bytes 1 --subject size:git:lfs", narrow),
            ("quota rules edit tight --bytes 1", narrow),
            ("quota groups create small --rule tight", group),
            ("quota groups add-rule small tight", group),
            ("quota groups remove-rule small tight", group),
            ("admin quota group add-user small ada", group),
        ] {
            let (_, said) = ran(line);
            said.result.unwrap();
            assert!(said.err.contains(says), "{line}: {}", said.err);
            assert!(said.err.contains("--bytes unlimited --subject size:all`"), "{}", said.err);
            t::assert_pasteable(&said.err);
        }
        // `small` has a rule on everything left, and `empty` never had this one.
        assert_eq!(ran("quota rules delete tight --yes").1.err, "");

        let only =
            r#"[{"name":"small","rules":[{"name":"all","limit":-1,"subjects":["size:all"]}]}]"#;
        let at = "/api/v1/admin/quota";
        let on = |fake, method: &str, path: &str, reply| {
            t::on(fake, method, &format!("{at}/{path}"), reply)
        };
        let fake = on(t::transport(), "GET", "groups", Canned::json(200, only));
        let fake = Arc::new(on(fake, "DELETE", "rules/all", t::empty()));
        let said = t::run_both(&["quota", "rules", "delete", "all", "--yes"], &fake, t::checkout);
        assert!(said.err.contains("group small everything that takes storage"), "{}", said.err);

        // Before the user is in it, and not at all where a rule covers everything.
        let whole =
            r#"{"name":"small","rules":[{"name":"all","limit":1,"subjects":["size:all"]}]}"#;
        let fake = on(t::transport(), "GET", "groups/small", Canned::json(200, whole));
        let fake = Arc::new(on(fake, "PUT", "groups/small/users/ada", t::empty()));
        let argv = ["quota", "groups", "add-user", "small", "ada"];
        assert_eq!(t::run_both(&argv, &fake, t::checkout).err, "");
        let sent: Vec<_> = fake.calls().iter().map(|c| c.method.to_string()).collect();
        assert_eq!(sent, ["GET", "PUT"]);
    }

    /// Bug this prevents: a change that was made reported as failed, because what the group
    /// covers now could not be read.
    #[test]
    fn a_group_that_cannot_be_read_does_not_fail_the_change_to_it() {
        let put = "/api/v1/admin/quota/groups/small/rules/tight";
        let fake = t::on(t::transport(), "PUT", put, t::empty());
        let read = "/api/v1/admin/quota/groups/small";
        let fake = Arc::new(t::on(fake, "GET", read, Canned::json(500, "{}")));
        let argv = ["quota", "groups", "add-rule", "small", "tight"];
        let said = t::run_both(&argv, &fake, t::checkout);
        said.result.unwrap();
        assert!(said.err.contains("could not check what the rules of small cover"), "{}", said.err);
    }

    /// Bug this prevents: an edit of the subjects alone that sends a limit, which for a field left
    /// at zero is a quota of nothing at all. Forgejo keeps what the body leaves out.
    #[test]
    fn a_rule_edit_sends_only_what_was_named() {
        for (flags, want) in [
            (["--subject", "size:git:lfs"], serde_json::json!({"subjects": ["size:git:lfs"]})),
            (["--bytes", "1KiB"], serde_json::json!({"limit": 1024})),
        ] {
            let fake = admin_routes();
            let argv = [&["quota", "rules", "edit", "tight"][..], &flags].concat();
            t::run_argv(&argv, Arc::clone(&fake), t::checkout).unwrap();
            assert_eq!(t::body(&fake, "PATCH", "/api/v1/admin/quota/rules/tight"), want);
            assert_eq!(fake.calls().len(), 1, "no request to read what Forgejo keeps by itself");
        }
    }

    /// Bug this prevents: `--rule` with a typing mistake, for which Forgejo makes a new rule that
    /// covers nothing, reported as a group with a limit.
    #[test]
    fn a_rule_made_of_a_typing_mistake_is_said() {
        let conjured = r#"{"name":"small","rules":[{"name":"tihgt","limit":0,"subjects":[]}]}"#;
        let fake = Arc::new(t::on(
            t::transport(),
            "POST",
            "/api/v1/admin/quota/groups",
            Canned::json(201, conjured),
        ));
        let argv = ["quota", "groups", "create", "small", "--rule", "tihgt"];
        let said = t::run_both(&argv, &fake, t::checkout).err;
        assert!(said.contains("rule tihgt covers no subject, so it allows nothing"), "{said}");
        assert!(
            said.contains("`fjo quota rules edit tihgt --host forge.test --subject size:all`"),
            "{said}"
        );
    }

    /// Bug this prevents: printing `-1` as a byte count, and a limit of nothing as "0 B".
    #[test]
    fn limits_are_spelled_in_words_where_the_number_would_mislead() {
        assert_eq!(limit_of(-1), "unlimited");
        assert_eq!(limit_of(0), "0 (nothing may be stored)");
        assert_eq!(limit_of(1024), "1.0 KiB");
    }
}
