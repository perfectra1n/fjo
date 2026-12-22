//! `fjo workflow` — Actions workflow files: list, inspect, dispatch, enable, disable.
//!
//! # What the API does and does not give us
//!
//! Forgejo 16.0.4 has **exactly one** workflow endpoint:
//! `POST /repos/{owner}/{repo}/actions/workflows/{workflowfilename}/dispatches`. There is no
//! `GET …/actions/workflows` and no enable/disable route — both exist in Gitea and neither was
//! carried into Forgejo. So:
//!
//! * **`list` and `view` are built from the contents API.** The workflow directory
//!   (`.forgejo/workflows`, `.gitea/workflows`, `.github/workflows`: Forgejo uses the first
//!   that exists) is listed, and each file is read and scanned by [`yaml`]. That is what makes the
//!   `DISPATCH` and `RUNS-ON` columns possible, and `RUNS-ON` is the column that matters on
//!   Forgejo, because a label no runner carries means the run waits forever (see [`crate::cmd::run`]).
//! * **`enable` and `disable` go through the web session.** Only the web UI can switch a workflow
//!   on or off: `POST /{owner}/{repo}/actions/{enable,disable}` with the file's name as
//!   `workflow`, for an administrator of the repository. Like `fjo project` and `fjo pr resolve`,
//!   they need `fjo auth login --with-password` once. Nothing answers which workflows are
//!   disabled, so `list` cannot say.
//!
//! # Dispatch takes a *filename*, not an id
//!
//! `{workflowfilename}` is `ci.yml`, or `nightly/ci.yml` for a file in a directory below: the
//! path under the workflow directory, not a number — unlike GitHub, where the same command takes
//! either. `fjo workflow run ci.yml` and `fjo workflow run .forgejo/workflows/ci.yml` both
//! work: the path form is resolved against the discovered files and only the name is sent.
//!
//! # `-f`, `-F`, and where `gh`'s `--json` went
//!
//! Inputs use `crate::api::fields`, the *same* parser as `fjo api`, so `-f` (always a string)
//! and `-F` (typed, `@file`, `@-` for stdin) cannot mean two different things at two layers.
//! `gh workflow run --json` reads an input object from stdin; here that is **`--input -`**,
//! spelled like `fjo api --input`, because `--json` is a global output selector in `fjo` and
//! one flag cannot be both. Note that Actions inputs are strings on the wire — `-F count=3`
//! sends `"3"` — which is Forgejo's schema, not a conversion of ours.

pub(crate) mod yaml;

use std::collections::BTreeMap;
use std::path::Path;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, NotFound, Resource, Result};
use forgejo_core::http::{Method, redact};
use forgejo_core::types::ids::RunId;
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_core::web::WebBody;
use forgejo_model::ContentsResponse;
use futures::{StreamExt, TryStreamExt};
use serde_json::Value;

use crate::api::fields::{self, Typing};
use crate::cmd::support::render::{Blank, YesNo};
use crate::cmd::support::resolve::{self, Matching, Miss};
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::cmd::{run, support};
use crate::global::GlobalOpts;
use crate::output::project::{FieldKind, FieldSpec, levenshtein};
use crate::runtime::Runtime;

/// Where Forgejo looks for workflow files, in order. It uses the **first that exists** and no
/// other, even when that one holds no workflow: a repository with `.forgejo/workflows` never
/// runs what is in `.github/workflows` (`modules/actions/workflows.go`, `ListWorkflows`).
const WORKFLOW_DIRS: [&str; 3] = [".forgejo/workflows", ".gitea/workflows", ".github/workflows"];

/// How many workflow files [`list`] reads at once.
///
/// Bounded rather than "all of them at once": an unbounded burst against a self-hosted instance
/// behind a reverse proxy trips its rate limit, and `forgejo_core::http`'s retry layer then spends
/// back in backoff everything the concurrency bought. Six is enough to hide the round trip of the
/// handful of workflows a repository has.
const READ_CONCURRENCY: usize = 6;

/// The shape `list` and `view` emit.
///
/// Nine keys, and none of them invented: `path`, `name`, `sha` and `html_url` are
/// `ContentsResponse`'s own; `workflow_name`, `dispatch`, `events`, `runs_on` and `jobs` are
/// named after the keys in the workflow file itself (`name`, `on.workflow_dispatch`, `on`,
/// `runs-on`, `jobs`). There is no API object for "a workflow" to borrow names from, because
/// there is no API for workflows.
pub(crate) const WORKFLOW_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "path", kind: FieldKind::Str, doc: "path of the file in the repository" },
    FieldSpec { name: "name", kind: FieldKind::Str, doc: "the file's name" },
    FieldSpec { name: "workflow_name", kind: FieldKind::Str, doc: "the workflow's `name:`" },
    FieldSpec { name: "dispatch", kind: FieldKind::Bool, doc: "declares workflow_dispatch" },
    FieldSpec { name: "events", kind: FieldKind::Json, doc: "the events under `on:`" },
    FieldSpec { name: "runs_on", kind: FieldKind::Json, doc: "runner labels the jobs ask for" },
    FieldSpec { name: "jobs", kind: FieldKind::Json, doc: "job ids in the file" },
    FieldSpec { name: "sha", kind: FieldKind::Str, doc: "blob sha of the file" },
    FieldSpec { name: "html_url", kind: FieldKind::Str, doc: "web URL of the file" },
];

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the repository's workflow files, with their triggers and runner labels
    List(ListArgs),
    /// Show one workflow: its triggers, dispatch inputs, jobs and labels
    View(ViewArgs),
    /// Start a workflow that declares `workflow_dispatch`
    Run(RunArgs),
    /// Let a disabled workflow run again (needs a web session: see `fjo auth login --help`)
    Enable(ToggleArgs),
    /// Stop a workflow from running on events (needs a web session: see `fjo auth login --help`)
    Disable(ToggleArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Read the workflows at this ref instead of the default branch
    #[arg(long = "ref", value_name = "REF", value_parser = crate::args::ref_name)]
    pub git_ref: Option<String>,
    /// Only workflows that can be started with `fjo workflow run`
    #[arg(long)]
    pub dispatchable: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The workflow: its file (`ci.yml`, or the full path), or its name
    #[arg(value_name = "WORKFLOW")]
    pub file: String,
    /// Print the file itself instead of a summary
    #[arg(long)]
    pub yaml: bool,
    /// Read the workflow at this ref instead of the default branch
    #[arg(long = "ref", value_name = "REF", value_parser = crate::args::ref_name)]
    pub git_ref: Option<String>,
    /// Open the workflow's runs in a browser instead
    #[arg(short = 'w', long, conflicts_with_all = ["yaml", "git_ref"])]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct RunArgs {
    /// The workflow: its file (`ci.yml`, or the full path), or its name
    #[arg(value_name = "WORKFLOW")]
    pub file: String,
    /// The ref to run on; defaults to the checked-out branch, else the default branch
    #[arg(short = 'r', long = "ref", value_name = "REF", value_parser = crate::args::ref_name)]
    pub git_ref: Option<String>,
    /// An input as a string: `-f environment=staging`
    #[arg(short = 'f', long = "raw-field", value_name = "KEY=VALUE")]
    pub raw_field: Vec<String>,
    /// A typed input: `-F verbose=true`, `-F notes=@file`, `-F notes=@-`
    #[arg(short = 'F', long = "field", value_name = "KEY=VALUE")]
    pub field: Vec<String>,
    /// Read all inputs as one JSON object from a file; `-` means stdin
    #[arg(long, value_name = "FILE")]
    pub input: Option<String>,
    /// Print each job's log as it is written, then exit non-zero unless the run passed
    #[arg(long)]
    pub follow: bool,
    /// How long to wait between polls while following (`5`, `5s`, `1m`)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = run::FOLLOW_INTERVAL,
          requires = "follow")]
    pub interval: support::Interval,
    /// Stop following after this long, exiting 8; the run goes on (`10m`, `1h`; `0` waits for ever)
    #[arg(long, value_name = "DURATION", requires = "follow")]
    pub timeout: Option<support::Timeout>,
}

#[derive(Debug, ClapArgs)]
pub struct ToggleArgs {
    /// The workflow: its file (`ci.yml`, or the full path), or its name
    #[arg(value_name = "WORKFLOW")]
    pub file: String,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, &api, a).await,
            Cmd::View(a) => view(rt, emit, globals, &api, a).await,
            Cmd::Run(a) => dispatch(rt, emit, globals, &api, a).await,
            Cmd::Enable(a) => toggle(rt, globals, &api, a, true).await,
            Cmd::Disable(a) => toggle(rt, globals, &api, a, false).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Local(WORKFLOW_FIELDS),
        Cmd::View(a) if a.yaml => {
            FieldTable::Prose("`--yaml` prints the workflow file, not a JSON document")
        }
        Cmd::View(_) => FieldTable::Local(WORKFLOW_FIELDS),
        Cmd::Run(a) if a.follow => {
            FieldTable::Prose("`--follow` prints the run's logs, not a JSON document")
        }
        Cmd::Run(_) => FieldTable::Op("DispatchWorkflow"),
        Cmd::Enable(_) | Cmd::Disable(_) => FieldTable::REPORTS,
    }
}

// ------------------------------------------------------------------------------------- list

async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let files = discover(api, &slug, args.git_ref.as_deref()).await?;
    let window = support::Window::new(globals);

    // Before any fetching, so that `--limit` caps the requests and not only the rows printed.
    // With `--dispatchable` the files have to be read to know which ones count towards it.
    let mut total = files.len();
    let mut entries: Vec<ContentsResponse> = files;
    if !args.dispatchable {
        window.apply_vec(&mut entries);
    }
    // One request per file. That is the price of the columns that matter: without reading the
    // file there is no way to know whether it can be dispatched or which labels it needs, and
    // a repository has a handful of workflows, not hundreds. They are read [`READ_CONCURRENCY`]
    // at a time rather than one after another: nothing is printed until `emit.list_value` below, so
    // the serial version was N round trips for a table that could not appear until the last one
    // came back anyway.
    let parsed = read_all(api, &slug, &entries, args.git_ref.as_deref()).await?;

    let mut rows: Vec<(ContentsResponse, yaml::Parsed)> = entries
        .into_iter()
        .zip(parsed)
        .filter(|(_, p)| !args.dispatchable || p.dispatchable() != Some(false))
        .collect();
    let noun = if args.dispatchable { "dispatchable workflows" } else { "workflows" };
    let no_files = total == 0;
    if args.dispatchable {
        total = rows.len();
        window.apply_vec(&mut rows);
    }

    let value = Value::Array(rows.iter().map(|(e, p)| as_json(e, p)).collect());
    let shown = Shown::truncated(noun).total(Some(total as u64)).window(window);
    emit.list_value(value, rows.len(), shown, |t| {
        t.headers(["NAME", "FILE", "DISPATCH", "RUNS-ON", "EVENTS", "JOBS"]);
        for (entry, parsed) in &rows {
            t.row([
                parsed.display_name(&entry.path),
                entry.name.clone(),
                dispatch_cell(parsed),
                join(&parsed.runs_on),
                join(&parsed.events),
                join(&parsed.jobs),
            ]);
        }
    })?;
    // Only of the repository: a page past the end, or no file that can be dispatched, says so
    // itself.
    if no_files {
        support::note(
            rt.term(),
            &format!(
                "no workflow files in {slug}; Forgejo reads the first of {} that exists",
                WORKFLOW_DIRS.join(", ")
            ),
        );
    }
    Ok(())
}

// ------------------------------------------------------------------------------------- view

async fn view(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ViewArgs,
) -> Result<()> {
    let here = rt.repo(globals)?;
    let slug = here.slug.clone();
    let entry = named_or_file(api, &slug, &args.file, args.git_ref.as_deref()).await?;
    if args.web {
        let runs = support::WebUrl::root(rt).repo(&slug)?.path("actions");
        return support::Interact::of(rt).open(&runs.query(&[("workflow", &entry.name)]));
    }
    let source = read_source(api, &slug, &entry.path, args.git_ref.as_deref()).await?;

    if args.yaml {
        return emit.text(&source);
    }

    let parsed = yaml::parse(&source);
    let mut rows = vec![
        ("name".to_owned(), parsed.display_name(&entry.path)),
        ("path".to_owned(), entry.path.clone()),
        ("events".to_owned(), join(&parsed.events)),
        ("runs-on".to_owned(), join(&parsed.runs_on)),
        ("jobs".to_owned(), join(&parsed.jobs)),
        (
            "dispatch".to_owned(),
            if parsed.dispatchable() == Some(false) {
                "no (the file declares no workflow_dispatch trigger)".to_owned()
            } else {
                let start = here.command_with("workflow run", &[&entry.name]);
                let start = match &args.git_ref {
                    Some(r) => start.flag_value("--ref", r),
                    None => start,
                };
                match parsed.dispatchable() {
                    Some(_) => format!("yes: `{start}`"),
                    None => format!("fjo cannot read the file's `on:`; try `{start}`"),
                }
            },
        ),
    ];
    // The inputs are the reason to run `view` before `run`: they are the only place the legal
    // values of a `choice` input are written down.
    for input in parsed.dispatch.iter().flatten() {
        let mut described = input.kind_or_default().to_owned();
        if !input.options.is_empty() {
            described.push_str(&format!(" ({})", input.options.join("|")));
        }
        if input.required {
            described.push_str(" [required]");
        }
        if !input.default.is_empty() {
            described.push_str(&format!(" default {}", input.default));
        }
        rows.push((format!("input {}", input.name), described));
    }
    rows.push(("url".to_owned(), entry.html_url.clone()));
    if !globals.wants_machine_output() {
        rows.extend(recent_runs(api, &slug, &entry.name).await);
    }

    emit.detail(as_json(&entry, &parsed), rows)
}

/// The DISPATCH cell: `?` where the file's `on:` is more than fjo reads.
fn dispatch_cell(parsed: &yaml::Parsed) -> String {
    match parsed.dispatchable() {
        Some(yes) => support::render::yes_no(yes, YesNo::YesBlank).to_owned(),
        None => "?".to_owned(),
    }
}

/// How many of a workflow's newest runs `view` shows.
const RECENT_RUNS: i32 = 5;

/// The newest runs of `workflow`, as rows. They are context: when they cannot be read, the row
/// says so and the workflow is shown all the same.
async fn recent_runs(api: &Api, slug: &RepoSlug, workflow: &str) -> Vec<(String, String)> {
    let q = query::ListActionRunsQuery {
        workflow_id: Some(workflow.to_owned()),
        limit: Some(RECENT_RUNS),
        ..Default::default()
    };
    match api.run().list(&slug.owner, &slug.name, &q).await {
        Ok(listed) if listed.workflow_runs.is_empty() => {
            vec![("runs".to_owned(), "none".to_owned())]
        }
        Ok(listed) => {
            let row = |r: &forgejo_model::ActionRun| {
                let when = support::render::ago(r.created.as_ref(), Blank::Dash);
                let what = [r.status.as_str(), &r.title, &r.prettyref, &when].join(" · ");
                (format!("run {}", r.id), what)
            };
            listed.workflow_runs.iter().take(RECENT_RUNS as usize).map(row).collect()
        }
        Err(e) => vec![("runs".to_owned(), format!("could not be read ({e})"))],
    }
}

// --------------------------------------------------------------------------------- dispatch

async fn dispatch(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &RunArgs,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let mut inputs = collect_inputs(args)?;

    let git_ref = match &args.git_ref {
        Some(r) => r.clone(),
        None => resolve::current_or_default_branch(rt.git(), api, rt.repo(globals)?).await?,
    };

    // The name, not a path and not an id: that is what the endpoint takes. Looked up at the ref
    // it is started on, as the server does.
    let entry = match named_or_file(api, &slug, &args.file, Some(&git_ref)).await {
        Ok(entry) => Some(entry),
        // A name is no id: only its file has one.
        Err(e) if !is_workflow_file(&args.file) => return Err(e),
        // A path that is not the file Forgejo runs under that name would start the other one.
        Err(e) if !same_without_looking(&args.file, &e) => return Err(e),
        // Unreadable, or missing: the server decides.
        Err(_) => None,
    };
    let filename = match &entry {
        Some(e) => e.name.clone(),
        None => workflow_id(&args.file).to_owned(),
    };

    // Validate against the file when we can read it. Doing this before the request turns
    // "the run started and did nothing" into a message naming the input.
    let source = match &entry {
        Some(e) => read_source(api, &slug, &e.path, Some(&git_ref)).await.ok(),
        None => None,
    };
    if let Some(source) = source {
        let parsed = yaml::parse(&source);
        if let Some(declared) = &parsed.dispatch
            && support::can_prompt(rt)
        {
            prompt_inputs(declared, &mut inputs, ask_input)?;
        }
        let list =
            support::Reach::of(globals).in_repo("workflow list", &slug).flag("--dispatchable");
        for warning in check_inputs(&parsed, &inputs, &filename, &list)? {
            support::warn(&warning);
        }
    } else if !inputs.is_empty() {
        support::warn(&format!(
            "warning: fjo could not read {filename} to check the inputs; Forgejo ignores the ones \
             it does not declare"
        ));
    }

    let body = forgejo_model::DispatchWorkflowOption {
        inputs: Some(inputs.clone()),
        r#ref: git_ref.clone(),
        // Always asked for, for two reasons: the caller wants the run id it just created, and the
        // generated method decodes a `DispatchWorkflowRun` — with `false` the server answers 204
        // with an empty body and the decode fails on a request that in fact succeeded.
        return_run_info: Some(true),
    };
    let started = api.workflow().dispatch(&slug.owner, &slug.name, &filename, &body).await?;

    if args.follow {
        // Said on stderr, always: whoever keeps the logs still needs to know which run they are.
        let number = started.run_number;
        support::warn(&format!(
            "started run {} (#{number}) of {filename} on {git_ref}",
            started.id
        ));
        let here = rt.repo(globals)?;
        return run::follow_to_its_end(
            emit,
            api,
            here,
            RunId::new(started.id),
            args.interval,
            args.timeout,
        )
        .await;
    }

    emit.detail(
        support::to_value(&started)?,
        vec![
            ("workflow".to_owned(), filename.clone()),
            ("ref".to_owned(), git_ref),
            ("run".to_owned(), started.id.to_string()),
            ("run number".to_owned(), started.run_number.to_string()),
            ("jobs".to_owned(), started.jobs.join(", ")),
            ("next".to_owned(), rt.repo(globals)?.command(&format!("run watch {}", started.id))),
        ],
    )
}

/// Ask with `ask` for the inputs the command line did not give: each required one, and every one
/// when none was given at all. One with a default is left out, and Forgejo applies the file's own:
/// what [`yaml`] read of it is for showing. An empty answer leaves the input out as well, which is
/// what Forgejo takes an empty value for (`resolveDispatchInput` in `services/actions`).
fn prompt_inputs(
    declared: &[yaml::Input],
    given: &mut BTreeMap<String, String>,
    mut ask: impl FnMut(&yaml::Input) -> Result<String>,
) -> Result<()> {
    let all = given.is_empty();
    for input in declared {
        if given.contains_key(&input.name) || input.default_declared || !(input.required || all) {
            continue;
        }
        let answer = ask(input)?;
        if !answer.is_empty() {
            given.insert(input.name.clone(), answer);
        }
    }
    Ok(())
}

/// One input, asked for as what it is: a choice is picked from its options, a boolean from two.
fn ask_input(input: &yaml::Input) -> Result<String> {
    let needed = support::interact::Needed::Flag("-f NAME=VALUE");
    let two = ["false".to_owned(), "true".to_owned()];
    let options: &[String] = match input.kind_or_default() {
        "boolean" => &two,
        _ => input.choices(),
    };
    if options.is_empty() {
        let help = Some(input.description.as_str()).filter(|d| !d.is_empty());
        return support::interact::ask_with_help(needed, &input.name, None, help);
    }
    let chosen = support::interact::select(needed, &input.name, options)?;
    Ok(options.get(chosen).cloned().unwrap_or_default())
}

/// `-f`, `-F` and `--input` into the one `inputs` map the endpoint accepts.
///
/// Everything becomes a string, because that is what `DispatchWorkflowOption.inputs` is: a
/// `map[string]string`. `-F verbose=true` therefore sends `"true"`, not `true` — the same value
/// the web UI's checkbox sends. A nested object or array is refused rather than serialised into
/// a string that no workflow could read.
fn collect_inputs(args: &RunArgs) -> Result<BTreeMap<String, String>> {
    let mut specs: Vec<(Typing, String)> = Vec::new();
    specs.extend(args.raw_field.iter().map(|v| (Typing::Raw, v.clone())));
    specs.extend(args.field.iter().map(|v| (Typing::Typed, v.clone())));

    let mut out = BTreeMap::new();
    if let Some(source) = &args.input {
        let bytes = read_input(source)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            support::usage(format!("--input {source}: that is not valid JSON ({e})"))
        })?;
        let Value::Object(map) = value else {
            return Err(support::usage(format!(
                "--input {source}: workflow inputs are a JSON object of key/value pairs, \
                 e.g. {{\"environment\":\"staging\"}}"
            )));
        };
        for (k, v) in map {
            out.insert(k.clone(), scalar(&k, &v)?);
        }
    }

    let parsed = fields::parse(&specs, &mut std::io::stdin())?;
    for field in parsed {
        if field.key.ends_with("[]") || field.key.contains('.') {
            return Err(support::usage(format!(
                "{:?}: a workflow input is a flat name; arrays and nested keys have no meaning \
                 here because Forgejo's inputs are a map of strings",
                field.key
            )));
        }
        let value = scalar(&field.key, &field.value)?;
        // Later wins, so `--input` can be overridden one field at a time.
        out.insert(field.key, value);
    }
    Ok(out)
}

/// A JSON scalar as the string the wire wants.
fn scalar(key: &str, value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        // `null` would arrive at the workflow as the string "null"; refusing is the honest
        // reading of "this input has no value".
        Value::Null => Err(support::usage(format!(
            "input {key:?} has no value; workflow inputs are strings, so pass one (or leave the \
             input out to use the workflow's default)"
        ))),
        Value::Array(_) | Value::Object(_) => Err(support::usage(format!(
            "input {key:?} is a {}; Forgejo's workflow inputs are strings, so pass a single value",
            if value.is_array() { "list" } else { "object" }
        ))),
    }
}

/// Compare the given inputs with the ones the file declares, and answer the warnings.
///
/// Forgejo refuses only a missing required input. It drops one the file does not declare, and
/// takes any value for a choice and anything but `true` for false (`Dispatch` in
/// `services/actions/workflows.go`), so the run would start without what was asked for. Each is
/// refused here before the request, but only when [`yaml::Parsed::on_understood`]: being wrong must
/// not block a dispatch that would have worked, so otherwise it is a warning.
///
/// `list` is the command that shows which workflows can be started.
fn check_inputs(
    parsed: &yaml::Parsed,
    given: &BTreeMap<String, String>,
    filename: &str,
    list: &Command,
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let mut objection = |said: String| {
        if parsed.on_understood {
            return Err(support::usage(said));
        }
        warnings.push(format!("warning: {said} (as far as fjo can read the file's `on:`)"));
        Ok(())
    };
    let none = Vec::new();
    let declared = match &parsed.dispatch {
        Some(declared) => declared,
        None if parsed.on_understood => {
            return Err(support::usage(format!(
                "{filename} declares no workflow_dispatch trigger, so it is not one to start by \
                 hand; add `on: workflow_dispatch:` to the file, or run `{list}` to see which \
                 workflows are"
            )));
        }
        None => &none,
    };

    // Forgejo takes an empty value for none. Every missing one is named at once, as each would
    // otherwise cost another try.
    let has = |name: &String| given.get(name).is_some_and(|v| !v.is_empty());
    let missing: Vec<&yaml::Input> =
        declared.iter().filter(|i| i.required && !i.default_declared && !has(&i.name)).collect();
    match missing.as_slice() {
        [] => {}
        [only] => objection(format!(
            "{filename} requires the input {:?}; pass it with {}",
            only.name,
            flag_for(only)
        ))?,
        many => objection(format!(
            "{filename} requires {} inputs that were not given; pass them with:\n{}",
            many.len(),
            many.iter().map(|i| format!("  {}", flag_for(i))).collect::<Vec<_>>().join("\n")
        ))?,
    }

    let undeclared: Vec<String> = given
        .keys()
        .filter(|key| !declared.iter().any(|i| i.name == **key))
        .map(|key| match close_to(key, declared) {
            Some(near) => format!("{key:?} (did you mean {near:?}?)"),
            None => format!("{key:?}"),
        })
        .collect();
    if !undeclared.is_empty() {
        let names: Vec<&str> = declared.iter().map(|i| i.name.as_str()).collect();
        let known = if names.is_empty() {
            "it declares none".to_owned()
        } else {
            format!("it declares {}", names.join(", "))
        };
        objection(format!(
            "{filename} declares no input {}, which Forgejo would ignore; {known}",
            undeclared.join(", ")
        ))?;
    }

    for input in declared {
        let Some(value) = given.get(&input.name).filter(|v| !v.is_empty()) else { continue };
        let boolean = input.kind_or_default() == "boolean";
        let options: Vec<&str> = if boolean {
            vec!["true", "false"]
        } else {
            input.choices().iter().map(String::as_str).collect()
        };
        // Forgejo reads `on`, which a form's checkbox sends, as true.
        let legal = options.contains(&value.as_str()) || boolean && value == "on";
        if !options.is_empty() && !legal {
            objection(format!(
                "{value:?} is not one of the values {filename} lists for the input {:?}: {}",
                input.name,
                options.join(", ")
            ))?;
        }
    }
    Ok(warnings)
}

/// The declared input `key` is most likely a slip of.
fn close_to<'a>(key: &str, declared: &'a [yaml::Input]) -> Option<&'a str> {
    let folded = key.to_lowercase();
    declared
        .iter()
        .map(|i| (levenshtein(&folded, &i.name.to_lowercase()), i.name.as_str()))
        .filter(|(d, name)| *d <= 2 && *d < name.chars().count())
        .min()
        .map(|(_, name)| name)
}

/// `-f name=VALUE`, with the choices spelled out when the input declares any.
fn flag_for(input: &yaml::Input) -> String {
    format!(
        "-f {}=VALUE{}",
        input.name,
        if input.choices().is_empty() {
            String::new()
        } else {
            format!(" (one of {})", input.choices().join(", "))
        }
    )
}

// -------------------------------------------------------------------------- enable / disable

/// `POST /{owner}/{repo}/actions/{enable,disable}`, the web UI's own button.
///
/// Forgejo stores the name it is given without looking for the file, so a typo would answer
/// success and change nothing that runs. The file is therefore looked up first, on the default
/// branch, which is where the page the button is on takes its list from.
async fn toggle(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &ToggleArgs,
    enable: bool,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let filename = named_or_file(api, &slug, &args.file, None).await?.name;
    let verb = if enable { "enable" } else { "disable" };

    let path = format!("{}/{}/actions/{verb}", slug.owner, slug.name);
    let form = WebBody::Form(vec![("workflow".to_owned(), filename.clone())]);
    crate::web::submit(rt, Method::POST, &path, form).await.map_err(|e| match e.kind() {
        // One answer for both: the page is not there for whoever may not use it.
        ErrorKind::WebRefused { status: 403 | 404, .. } => e.with_hint(format!(
            "switching a workflow on or off takes an administrator of {slug}, and Actions turned \
             on in its settings"
        )),
        _ => e,
    })?;
    support::note(rt.term(), &format!("{verb}d {filename}"));
    Ok(())
}

// ---------------------------------------------------------------------------------- plumbing

/// Every workflow file Forgejo sees at `git_ref`, by path, each `name` being its path below the
/// workflow directory: the id the server knows it by.
///
/// As `ListWorkflows` reads them: the first of [`WORKFLOW_DIRS`] that exists, whatever is in it,
/// and the directories below it. Any answer but "not there" ends the search, so a directory that
/// cannot be read is not passed over for the next.
pub(crate) async fn discover(
    api: &Api,
    slug: &RepoSlug,
    git_ref: Option<&str>,
) -> Result<Vec<ContentsResponse>> {
    let mut unsure = None;
    for dir in WORKFLOW_DIRS {
        let Some(entries) = list_if_there(api, slug, dir, git_ref, &mut unsure).await? else {
            continue;
        };
        let mut files = Vec::new();
        let mut level = entries;
        // A level at a time, and [`READ_CONCURRENCY`] of its directories at once.
        while !level.is_empty() {
            let mut below = Vec::new();
            for entry in level {
                match entry.r#type.as_str() {
                    "dir" => below.push(entry.path),
                    "file" if is_workflow_file(&entry.name) => files.push(ContentsResponse {
                        name: workflow_id(&entry.path).to_owned(),
                        ..entry
                    }),
                    _ => {}
                }
            }
            let listed: Vec<Vec<ContentsResponse>> =
                futures::stream::iter(below.iter().map(|dir| list_dir(api, slug, dir, git_ref)))
                    .buffered(READ_CONCURRENCY)
                    .try_collect()
                    .await?;
            level = listed.into_iter().flatten().collect();
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(files);
    }
    unsure.map_or(Ok(Vec::new()), Err)
}

/// [`list_dir`], or `None` for a directory that is not there. `unsure` keeps the first such answer
/// that did not say whether it is the directory or the repository that is missing.
async fn list_if_there(
    api: &Api,
    slug: &RepoSlug,
    dir: &str,
    git_ref: Option<&str>,
    unsure: &mut Option<Error>,
) -> Result<Option<Vec<ContentsResponse>>> {
    match list_dir(api, slug, dir, git_ref).await {
        Ok(entries) => Ok(Some(entries)),
        Err(e) => match e.not_found() {
            Some(NotFound::Object | NotFound::Route) => Ok(None),
            Some(NotFound::Unprobed) => {
                unsure.get_or_insert(e);
                Ok(None)
            }
            Some(NotFound::Repository) | None => Err(e),
        },
    }
}

/// List one directory.
///
/// `get_contents` returns a `ContentsResponseOrList` because the route answers with a single
/// entry for a file and an array for a directory, which the specification does not say — see
/// `[one_or_many]` in the generator's `overrides.toml`. Here the path is always a directory, so
/// `into_vec` is the whole of the difference.
async fn list_dir(
    api: &Api,
    slug: &RepoSlug,
    dir: &str,
    git_ref: Option<&str>,
) -> Result<Vec<ContentsResponse>> {
    let mut query = query::RepoGetContentsQuery::default();
    if let Some(r) = git_ref {
        query = query.with_ref(r);
    }
    let entries = api.repo().get_contents(&slug.owner, &slug.name, dir, &query).await?;
    Ok(entries.into_vec())
}

/// The file the user named, by its name or its whole path. A path names that file and no other:
/// `.github/workflows/ci.yml` is not the `ci.yml` Forgejo runs from `.forgejo/workflows`.
///
/// Only the directory the file is in is listed, and one before it only to learn that it is not
/// there.
async fn resolve_file(
    api: &Api,
    slug: &RepoSlug,
    given: &str,
    git_ref: Option<&str>,
) -> Result<ContentsResponse> {
    let given = as_named(given);
    let id = workflow_id(given);
    let missing = || not_there(slug, given);
    // No path in a repository, a URL included: there is no such directory to ask for.
    if id.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err(missing());
    }
    let below = id.rsplit_once('/').map(|(dir, _)| dir);
    let mut unsure = None;
    for root in WORKFLOW_DIRS {
        let path = format!("{root}/{id}");
        // What is in another directory is not what was named, and what is in this one matters
        // only for whether it is there.
        let named = given == id || given == path;
        let dir = match below.filter(|_| named) {
            Some(below) => format!("{root}/{below}"),
            None => root.to_owned(),
        };
        let mut listed = list_if_there(api, slug, &dir, git_ref, &mut unsure).await?;
        if listed.is_none() && dir != root {
            let there = list_if_there(api, slug, root, git_ref, &mut unsure).await?.is_some();
            listed = there.then(Vec::new);
        }
        if let Some(entries) = listed {
            let hit = entries
                .into_iter()
                .find(|e| named && e.path == path && e.r#type == "file" && is_workflow_file(&path));
            return hit.map(|e| ContentsResponse { name: id.to_owned(), ..e }).ok_or_else(missing);
        }
    }
    Err(unsure.unwrap_or_else(missing))
}

/// The workflow the user named: its file, as [`resolve_file`] finds it, or its display `name:`.
///
/// Only the extension tells the two apart: a name may hold a slash (`Build / Deploy`), and a
/// workflow file always ends in `.yml` or `.yaml`. A name costs a read of every workflow file, and
/// two files with one name are refused, naming both.
async fn named_or_file(
    api: &Api,
    slug: &RepoSlug,
    given: &str,
    git_ref: Option<&str>,
) -> Result<ContentsResponse> {
    if is_workflow_file(given) {
        return resolve_file(api, slug, given, git_ref).await;
    }
    let files = discover(api, slug, git_ref).await?;
    let parsed = read_all(api, slug, &files, git_ref).await?;
    let named: Vec<(String, &ContentsResponse)> =
        files.iter().zip(&parsed).map(|(e, p)| (p.display_name(&e.path), e)).collect();
    match resolve::pick(&named, given, |(name, _)| name, Matching::IgnoreCase) {
        Ok((_, entry)) => Ok((*entry).clone()),
        Err(Miss::Ambiguous { hits }) => Err(support::usage(format!(
            "{} workflows of {slug} are named {given:?}: {}; pass the file instead",
            hits.len(),
            hits.iter().map(|(_, e)| e.name.as_str()).collect::<Vec<_>>().join(", ")
        ))),
        Err(Miss::None { .. }) => {
            let missing = not_there(slug, given);
            Err(if named.is_empty() {
                missing
            } else {
                let have: Vec<String> =
                    named.iter().map(|(name, e)| format!("{} ({name})", e.name)).collect();
                missing.with_hint(format!("its workflows are {}", have.join(", ")))
            })
        }
    }
}

/// No workflow `given` in `slug`.
fn not_there(slug: &RepoSlug, given: &str) -> Error {
    Error::new(ErrorKind::ResourceNotFound {
        kind: Resource::Workflow,
        id: redact::typed(given),
        slug: Some(slug.clone()),
        org: None,
        // Discovered locally: there was no server reply to quote.
        server_message: None,
    })
}

/// Read a workflow file's text.
///
/// `raw/{filepath}` rather than `contents/{filepath}`: the contents endpoint answers with
/// base64, and `fjo` has no base64 decoder (nor a reason to grow one for this).
async fn read_source(
    api: &Api,
    slug: &RepoSlug,
    path: &str,
    git_ref: Option<&str>,
) -> Result<String> {
    let q = query::RepoGetRawFileQuery { r#ref: git_ref.map(str::to_owned) };
    let (_, mut body) = api.repo().get_raw_file(&slug.owner, &slug.name, path, &q).await?;
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next().await {
        buf.extend_from_slice(&chunk?);
    }
    // Lossy: a workflow file is text, and a stray byte should not fail the command that was
    // going to tell you which labels it needs.
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn read_workflow(
    api: &Api,
    slug: &RepoSlug,
    path: &str,
    git_ref: Option<&str>,
) -> Result<yaml::Parsed> {
    Ok(yaml::parse(&read_source(api, slug, path, git_ref).await?))
}

/// Read every discovered file, [`READ_CONCURRENCY`] at a time, **in `entries` order**.
///
/// `buffered` rather than `buffer_unordered`: the returned vector is zipped straight back onto
/// `entries`, which [`discover`] has already sorted by path, and an unordered stream would
/// silently pair each row's columns with a different file's body. It also means the error this
/// returns is the first *in path order*, not the first to arrive — the same error the serial
/// loop this replaced used to report.
///
/// Split out from [`list`] so a `FakeTransport` test can count the requests without a
/// [`Runtime`].
async fn read_all(
    api: &Api,
    slug: &RepoSlug,
    entries: &[ContentsResponse],
    git_ref: Option<&str>,
) -> Result<Vec<yaml::Parsed>> {
    futures::stream::iter(
        entries.iter().map(|entry| read_workflow(api, slug, &entry.path, git_ref)),
    )
    .buffered(READ_CONCURRENCY)
    .try_collect()
    .await
}

fn as_json(entry: &ContentsResponse, parsed: &yaml::Parsed) -> Value {
    serde_json::json!({
        "path": entry.path,
        "name": entry.name,
        "workflow_name": parsed.display_name(&entry.path),
        "dispatch": parsed.dispatchable(),
        "events": parsed.events,
        "runs_on": parsed.runs_on,
        "jobs": parsed.jobs,
        "sha": entry.sha,
        "html_url": entry.html_url,
    })
}

pub(crate) fn is_workflow_file(name: &str) -> bool {
    name.ends_with(".yml") || name.ends_with(".yaml")
}

/// A workflow somebody typed, less the `./` a shell's completion or `find` puts in front.
fn as_named(given: &str) -> &str {
    given.trim_start_matches("./")
}

/// Whether the id of a workflow that `e` kept from being looked up is still that file's and no
/// other's. A name is its own id. A path may be another file's of the same name, which only the
/// listing says, unless it is in the first directory Forgejo reads: then nothing goes before it,
/// and only its not being there counts.
fn same_without_looking(given: &str, e: &Error) -> bool {
    let given = as_named(given);
    let in_the_first = || Path::new(given).starts_with(WORKFLOW_DIRS[0]);
    !given.contains('/') || (in_the_first() && !e.is_not_found())
}

/// The id of the workflow whose runs a command is about to change, the file looked up at `sha`
/// first: Forgejo keeps no directory with a run, so another file's path would select the runs of
/// its namesake. A name is taken as it is.
pub(crate) async fn id_to_change(
    api: &Api,
    slug: &RepoSlug,
    given: &str,
    sha: &CommitSha,
) -> Result<String> {
    let given = as_named(given);
    if !given.contains('/') {
        return Ok(given.to_owned());
    }
    match resolve_file(api, slug, given, Some(sha.as_str())).await {
        Ok(file) => Ok(file.name),
        Err(e) if same_without_looking(given, &e) => Ok(workflow_id(given).to_owned()),
        Err(e) => Err(e),
    }
}

/// What to say on stderr when runs are shown for a path in a directory Forgejo reads only when
/// there is none before it: they may be another file's. Nothing is changed by showing them, so
/// that costs no request.
pub(crate) fn other_directory_note(given: &str) -> Option<String> {
    let id = workflow_id(given);
    let first = WORKFLOW_DIRS[0];
    (id != as_named(given) && !Path::new(as_named(given)).starts_with(first)).then(|| {
        format!(
            "note: Forgejo records a run's workflow as {id}, without its directory; these are of \
             {first}/{id} where the repository has {first}"
        )
    })
}

/// The id of the workflow somebody named to filter runs by: a file as [`workflow_id`] reads it,
/// and anything else as the `name:` of a file on the default branch. A file is not looked up, as
/// the runs of one since removed are still there.
pub(crate) async fn id_of(api: &Api, slug: &RepoSlug, given: &str) -> Result<String> {
    if is_workflow_file(given) {
        return Ok(workflow_id(given).to_owned());
    }
    Ok(named_or_file(api, slug, given, None).await?.name)
}

/// Say [`other_directory_note`] about a `--workflow`, if there is one to say.
pub(crate) fn note_other_directory(given: Option<&str>) {
    if let Some(note) = given.and_then(other_directory_note) {
        support::warn(&note);
    }
}

/// Refuse a `--workflow` that names no file: not at `sha`, the commit the runs were looked up
/// for, and not on the default branch, whose files run for `pull_request_target`. A commit with
/// no run of a workflow that is not there says nothing about the commit.
pub(crate) async fn must_exist(
    api: &Api,
    slug: &RepoSlug,
    given: &str,
    sha: &CommitSha,
) -> Result<()> {
    match resolve_file(api, slug, given, Some(sha.as_str())).await {
        Err(e) if e.is_not_found() => resolve_file(api, slug, given, None).await.map(drop),
        found => found.map(drop),
    }
}

/// The id Forgejo gives a workflow file: its path below the workflow directory, which is what
/// `workflow_id` of a run holds. A name is its own id. The one reading of a workflow somebody
/// typed, here and in every `--workflow`.
pub(crate) fn workflow_id(given: &str) -> &str {
    let given = as_named(given);
    WORKFLOW_DIRS.iter().find_map(|dir| given.strip_prefix(dir)?.strip_prefix('/')).unwrap_or(given)
}

fn join(values: &[String]) -> String {
    if values.is_empty() { "-".to_owned() } else { values.join(", ") }
}

fn read_input(source: &str) -> Result<Vec<u8>> {
    if source == "-" {
        return support::read_stdin_bytes("--input -", &mut std::io::stdin());
    }
    std::fs::read(source).map_err(|e| support::usage(format!("--input {source}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use std::sync::Arc;

    fn dispatchable() -> Command {
        Command::new("workflow list").flag("--dispatchable")
    }

    fn api_for(fake: Arc<dyn forgejo_core::http::Transport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    fn run_args(raw: &[&str], typed: &[&str], input: Option<&str>) -> RunArgs {
        RunArgs {
            file: "ci.yml".to_owned(),
            git_ref: Some("main".to_owned()),
            raw_field: raw.iter().map(|s| (*s).to_owned()).collect(),
            field: typed.iter().map(|s| (*s).to_owned()).collect(),
            input: input.map(str::to_owned),
            follow: false,
            interval: "3".parse().unwrap(),
            timeout: None,
        }
    }

    const FORGEJO: &str = "/api/v1/repos/o/r/contents/.forgejo/workflows";
    const GITEA: &str = "/api/v1/repos/o/r/contents/.gitea/workflows";
    const GITHUB: &str = "/api/v1/repos/o/r/contents/.github/workflows";

    /// The repository `o/r` holding only `dirs`.
    fn repo_with(dirs: &[(&str, Canned)]) -> Arc<FakeTransport> {
        let mut fake = FakeTransport::new()
            .fallback(Canned::json(404, r#"{"message":"path does not exist"}"#))
            .on("GET".parse().unwrap(), "/api/v1/repos/o/r", Canned::json(200, "{}"));
        for (path, answer) in dirs {
            fake = fake.on("GET".parse().unwrap(), path, answer.clone());
        }
        Arc::new(fake)
    }

    fn dir_of(dir: &str, names: &[&str]) -> Canned {
        let entries: Vec<Value> = names
            .iter()
            .map(|n| {
                let kind = if n.contains('.') { "file" } else { "dir" };
                serde_json::json!({ "name": n, "path": format!("{dir}/{n}"), "type": kind })
            })
            .collect();
        Canned::json(200, Value::Array(entries).to_string())
    }

    async fn found(fake: &Arc<FakeTransport>) -> Result<Vec<ContentsResponse>> {
        let api = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake.clone())
            .retry(RetryPolicy::none())
            .build()
            .expect("a well-formed base URL");
        discover(&Api::new(api), &RepoSlug::new("o", "r"), None).await
    }

    fn asked(fake: &FakeTransport) -> Vec<String> {
        fake.calls().iter().map(|c| c.path.clone()).filter(|p| p.contains("/contents/")).collect()
    }

    /// Bug this prevents: workflows listed that Forgejo never runs. It uses the first of the
    /// three directories that exists, even one with no workflow in it.
    #[tokio::test]
    async fn only_the_first_directory_that_exists_is_read() {
        let github = || (GITHUB, dir_of(".github/workflows", &["gh.yml"]));
        let paths = |files: Vec<ContentsResponse>| -> Vec<String> {
            files.into_iter().map(|f| f.path).collect()
        };

        let fake = repo_with(&[
            (FORGEJO, dir_of(".forgejo/workflows", &["ci.yml", "README.md"])),
            github(),
        ]);
        assert_eq!(paths(found(&fake).await.unwrap()), [".forgejo/workflows/ci.yml"]);
        assert_eq!(asked(&fake), [FORGEJO]);

        let fake = repo_with(&[(FORGEJO, dir_of(".forgejo/workflows", &["README.md"])), github()]);
        assert!(found(&fake).await.unwrap().is_empty(), "an empty one still counts");

        let fake = repo_with(&[github()]);
        assert_eq!(paths(found(&fake).await.unwrap()), [".github/workflows/gh.yml"]);
        assert_eq!(asked(&fake), [FORGEJO, GITEA, GITHUB]);

        assert!(found(&repo_with(&[])).await.unwrap().is_empty());

        // A repository that is not there is not one without workflows.
        let gone = FakeTransport::new().fallback(Canned::json(404, r#"{"message":"no"}"#));
        let e = found(&Arc::new(gone)).await.expect_err("no repository");
        assert_eq!(e.not_found(), Some(NotFound::Repository), "{e:?}");
    }

    /// Bug this prevents: a directory that could not be read passed over for the next one, whose
    /// files are not the ones Forgejo runs.
    #[tokio::test]
    async fn an_unreadable_directory_is_reported_not_passed_over() {
        let fake = repo_with(&[
            (FORGEJO, Canned::json(500, r#"{"message":"boom"}"#)),
            (GITHUB, dir_of(".github/workflows", &["gh.yml"])),
        ]);
        let e = found(&fake).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ServerError { .. }), "{e:?}");
        assert_eq!(asked(&fake), [FORGEJO]);
    }

    /// Bug this prevents: a workflow in a directory below missing from the list, and its id cut
    /// to the last part of its path, which is another workflow's or none's.
    #[tokio::test]
    async fn a_workflow_below_the_directory_is_known_by_its_path_in_it() {
        let deeper = format!("{FORGEJO}/nightly");
        let fake = repo_with(&[
            (FORGEJO, dir_of(".forgejo/workflows", &["ci.yml", "nightly"])),
            (&deeper, dir_of(".forgejo/workflows/nightly", &["ci.yml"])),
        ]);
        let names: Vec<String> = found(&fake).await.unwrap().into_iter().map(|f| f.name).collect();
        assert_eq!(names, ["ci.yml", "nightly/ci.yml"]);

        let find = async |given: &str| {
            resolve_file(&api_for(fake.clone()), &RepoSlug::new("o", "r"), given, None).await
        };
        for (given, path) in [
            ("ci.yml", ".forgejo/workflows/ci.yml"),
            (".forgejo/workflows/ci.yml", ".forgejo/workflows/ci.yml"),
            ("nightly/ci.yml", ".forgejo/workflows/nightly/ci.yml"),
            (".forgejo/workflows/nightly/ci.yml", ".forgejo/workflows/nightly/ci.yml"),
        ] {
            assert_eq!(find(given).await.unwrap().path, path, "{given}");
        }
        // Another file of the same name is not the one that was named.
        for given in [".github/workflows/ci.yml", "weekly/ci.yml", "/ci.yml"] {
            let e = find(given).await.expect_err(given);
            assert_eq!(e.exit_code(), 5, "{given}: {e}");
        }
        // Nor is a URL, whose password stays out of the error.
        let e = find("https://me:s3cret@forge.test/o/r/ci.yml").await.expect_err("a URL");
        assert!(!e.to_string().contains("s3cret"), "{e}");
    }

    /// Bug this prevents: a file named in full costing a request for every directory there is, one
    /// after another.
    #[tokio::test]
    async fn a_named_file_lists_its_own_directory_and_no_other() {
        let below = |dir: &str| format!("{FORGEJO}/{dir}");
        let fake = || {
            repo_with(&[
                (FORGEJO, dir_of(".forgejo/workflows", &["ci.yml", "a", "b", "c"])),
                (&below("a"), dir_of(".forgejo/workflows/a", &["ci.yml"])),
                (&below("b"), dir_of(".forgejo/workflows/b", &["ci.yml"])),
                (&below("c"), dir_of(".forgejo/workflows/c", &["ci.yml"])),
            ])
        };
        for (given, listed) in [
            ("ci.yml", vec![FORGEJO.to_owned()]),
            (".forgejo/workflows/ci.yml", vec![FORGEJO.to_owned()]),
            ("b/ci.yml", vec![below("b")]),
            (".forgejo/workflows/b/ci.yml", vec![below("b")]),
            ("b/no.yml", vec![below("b")]),
            ("d/ci.yml", vec![below("d"), FORGEJO.to_owned()]),
            (".github/workflows/b/ci.yml", vec![FORGEJO.to_owned()]),
            ("https://me:s3cret@forge.test/ci.yml", vec![]),
            ("../ci.yml", vec![]),
        ] {
            let fake = fake();
            let slug = RepoSlug::new("o", "r");
            let found = resolve_file(&api_for(fake.clone()), &slug, given, None).await;
            assert_eq!(asked(&fake), listed, "{given}: {found:?}");
        }
        // Another root is read only once the ones before it are known not to be there.
        let github = repo_with(&[
            (GITHUB, dir_of(".github/workflows", &["n"])),
            (&format!("{GITHUB}/n"), dir_of(".github/workflows/n", &["ci.yml"])),
        ]);
        let slug = RepoSlug::new("o", "r");
        let file = ".github/workflows/n/ci.yml";
        let found = resolve_file(&api_for(github.clone()), &slug, file, None).await.unwrap();
        assert_eq!((found.path.as_str(), found.name.as_str()), (file, "n/ci.yml"));
        assert_eq!(asked(&github), [FORGEJO, GITEA, &format!("{GITHUB}/n")]);
    }

    /// Bug this prevents: `workflow list` waiting for each directory before it asks for the next.
    #[tokio::test]
    async fn the_directories_of_a_level_are_listed_at_once() {
        use forgejo_core::http::Transport;
        use forgejo_core::http::transport::{HttpRequest, Response};
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        /// Counts the requests that are waiting for an answer.
        struct Busy {
            fake: Arc<FakeTransport>,
            now: AtomicUsize,
            most: AtomicUsize,
        }
        impl Transport for Busy {
            fn execute(
                &self,
                req: HttpRequest,
            ) -> futures::future::BoxFuture<'_, Result<Response>> {
                Box::pin(async move {
                    let now = self.now.fetch_add(1, Relaxed) + 1;
                    self.most.fetch_max(now, Relaxed);
                    tokio::task::yield_now().await;
                    let answer = self.fake.execute(req).await;
                    self.now.fetch_sub(1, Relaxed);
                    answer
                })
            }
        }

        let dirs: Vec<String> = (0..10).map(|n| format!("d{n}")).collect();
        let names: Vec<&str> = dirs.iter().map(String::as_str).collect();
        let mut fake = FakeTransport::new().fallback(Canned::json(404, "{}")).on(
            "GET".parse().unwrap(),
            FORGEJO,
            dir_of(".forgejo/workflows", &names),
        );
        for dir in &dirs {
            let listing = dir_of(&format!(".forgejo/workflows/{dir}"), &["ci.yml"]);
            fake = fake.on("GET".parse().unwrap(), &format!("{FORGEJO}/{dir}"), listing);
        }
        let busy = Arc::new(Busy {
            fake: Arc::new(fake),
            now: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
        });
        let found = discover(&api_for(busy.clone()), &RepoSlug::new("o", "r"), None).await.unwrap();
        assert_eq!(found.len(), dirs.len());
        assert_eq!(busy.fake.call_count(), dirs.len() + 1);
        assert_eq!(busy.most.load(Relaxed), READ_CONCURRENCY);
    }

    /// Bug this prevents: `workflow run .github/workflows/ci.yml` starting `ci.yml` in
    /// `.forgejo/workflows`, the only one Forgejo runs, because the path was cut to its name.
    #[test]
    fn dispatch_never_starts_another_file_of_the_same_name() {
        use crate::cmd::support::testing;

        let post = |id: &str| format!("/api/v1/repos/o/r/actions/workflows/{id}/dispatches");
        for (given, sent) in [
            ("ci.yml", Some("ci.yml")),
            (".forgejo/workflows/ci.yml", Some("ci.yml")),
            ("./.forgejo/workflows/ci.yml", Some("ci.yml")),
            ("nightly/ci.yml", Some("nightly%2Fci.yml")),
            (".github/workflows/ci.yml", None),
        ] {
            let mut fake = FakeTransport::new()
                .fallback(Canned::json(404, r#"{"message":"path does not exist"}"#))
                .on(
                    testing::method("GET"),
                    FORGEJO,
                    dir_of(".forgejo/workflows", &["ci.yml", "nightly"]),
                )
                .on(
                    testing::method("GET"),
                    &format!("{FORGEJO}/nightly"),
                    dir_of(".forgejo/workflows/nightly", &["ci.yml"]),
                );
            for id in ["ci.yml", "nightly%2Fci.yml"] {
                let started = Canned::json(201, r#"{"id":12,"run_number":3,"jobs":["build"]}"#);
                fake = fake.on(testing::method("POST"), &post(id), started);
            }
            let fake = Arc::new(fake);
            let argv = ["workflow", "run", given, "--ref", "main"];
            let result = testing::run_argv(&argv, fake.clone(), testing::checkout);
            let posted: Vec<String> =
                fake.calls().into_iter().filter(|c| c.method == *"POST").map(|c| c.path).collect();
            assert_eq!(posted, sent.map(post).into_iter().collect::<Vec<_>>(), "{given}");
            assert_eq!(result.is_ok(), sent.is_some(), "{given}: {result:?}");
        }
    }

    /// Bug this prevents: `workflow run .github/workflows/ci.yml` starting the `ci.yml` in
    /// `.forgejo/workflows` when a directory answers 403 or 500, as if the path had been checked.
    #[test]
    fn dispatch_starts_no_path_it_could_not_check() {
        use crate::cmd::support::testing;

        let post = "/api/v1/repos/o/r/actions/workflows/ci.yml/dispatches";
        for status in [403, 500] {
            for (given, starts) in [
                ("ci.yml", true),
                (".forgejo/workflows/ci.yml", true),
                (".github/workflows/ci.yml", false),
                ("nightly/ci.yml", false),
            ] {
                let fake = FakeTransport::new()
                    .fallback(Canned::json(404, "{}"))
                    .on(testing::method("GET"), FORGEJO, Canned::json(status, "{}"))
                    .on(
                        testing::method("POST"),
                        post,
                        Canned::json(201, r#"{"id":12,"run_number":3,"jobs":["build"]}"#),
                    );
                let fake = Arc::new(fake);
                let argv = ["workflow", "run", given, "--ref", "main", "--no-retry"];
                let result = testing::run_argv(&argv, fake.clone(), testing::checkout);
                assert_eq!(
                    testing::calls(&fake, "POST", post).len(),
                    usize::from(starts),
                    "{given}"
                );
                assert_eq!(result.is_ok(), starts, "{status} {given}: {result:?}");
            }
        }
    }

    #[test]
    fn a_path_that_may_be_another_files_is_said_to_be() {
        for (given, noted) in [
            ("ci.yml", false),
            ("a/ci.yml", false),
            ("./.forgejo/workflows/ci.yml", false),
            (".gitea/workflows/ci.yml", true),
            ("./.github/workflows/a/ci.yml", true),
        ] {
            assert_eq!(other_directory_note(given).is_some(), noted, "{given}");
        }
    }

    #[test]
    fn an_id_is_the_path_below_a_workflow_directory() {
        for (given, id) in [
            ("ci.yml", "ci.yml"),
            (".github/workflows/ci.yml", "ci.yml"),
            (".gitea/workflows/a/b.yml", "a/b.yml"),
            ("./.forgejo/workflows/ci.yml", "ci.yml"),
            ("./ci.yml", "ci.yml"),
            ("a/b.yml", "a/b.yml"),
            ("docs/.github/workflows/ci.yml", "docs/.github/workflows/ci.yml"),
            (".github/workflowsx/ci.yml", ".github/workflowsx/ci.yml"),
        ] {
            assert_eq!(workflow_id(given), id, "{given}");
        }
    }

    /// Bug this prevents: one request per file and no more — `--limit` caps the *requests* by
    /// capping the slice this is given, and a concurrent read that fanned out over everything
    /// `discover` found would quietly undo that.
    ///
    /// The answers come back in the opposite order to the requests, so a table built in the order
    /// of arrival would show each row with another file's columns.
    #[tokio::test]
    async fn every_workflow_file_is_read_once_and_the_bodies_stay_in_path_order() {
        use forgejo_core::http::Transport;
        use forgejo_core::http::transport::{HttpRequest, Response};

        /// Answers the first request last: each waits for as many turns as are left in `turns`.
        struct LastFirst {
            fake: Arc<FakeTransport>,
            turns: std::sync::atomic::AtomicUsize,
        }
        impl Transport for LastFirst {
            fn execute(
                &self,
                req: HttpRequest,
            ) -> futures::future::BoxFuture<'_, Result<Response>> {
                let turns = self.turns.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async move {
                    for _ in 0..turns * 10 {
                        tokio::task::yield_now().await;
                    }
                    self.fake.execute(req).await
                })
            }
        }

        let names = ["a.yml", "b.yml", "c.yml"];
        let mut fake = FakeTransport::new();
        for name in names {
            let path = format!("/api/v1/repos/o/r/raw/.forgejo/workflows/{name}");
            let body = format!("name: from {name}\non: push\n");
            fake = fake.on("GET".parse().unwrap(), &path, Canned::text(200, body));
        }
        let fake = Arc::new(fake);
        let slow = LastFirst { fake: fake.clone(), turns: names.len().into() };
        let entries: Vec<ContentsResponse> = names
            .iter()
            .map(|n| ContentsResponse {
                name: (*n).to_owned(),
                path: format!(".forgejo/workflows/{n}"),
                r#type: "file".to_owned(),
                ..Default::default()
            })
            .collect();

        let parsed = read_all(&api_for(Arc::new(slow)), &RepoSlug::new("o", "r"), &entries, None)
            .await
            .unwrap();
        let names: Vec<String> =
            parsed.iter().zip(&entries).map(|(p, e)| p.display_name(&e.path)).collect();
        assert_eq!(names, ["from a.yml", "from b.yml", "from c.yml"]);
        assert!(fake.calls()[0].path.ends_with("c.yml"), "the last one asked was answered first");
        assert_eq!(fake.call_count(), entries.len());
    }

    /// Bug this prevents: `--workflow CI` sent as a file name, which no run has, so a repository
    /// full of CI runs listed as having none. A name that two files share is refused, not guessed.
    #[tokio::test]
    async fn a_workflow_is_found_by_its_name() {
        use forgejo_core::error::render::{Color, render};

        let raw = |n: &str| format!("/api/v1/repos/o/r/raw/.forgejo/workflows/{n}");
        let mut fake = FakeTransport::new().on(
            "GET".parse().unwrap(),
            "/api/v1/repos/o/r/contents/.forgejo/workflows",
            dir_of(".forgejo/workflows", &["a.yml", "b.yml", "c.yml", "d.yml"]),
        );
        for (file, name) in [("a.yml", "CI"), ("b.yml", "ci"), ("c.yml", "Docs"), ("d.yml", "docs")]
        {
            let body = format!("name: {name}\non: push\n");
            fake = fake.on("GET".parse().unwrap(), &raw(file), Canned::text(200, body));
        }
        let fake = Arc::new(fake);
        let api = api_for(fake.clone());
        let slug = RepoSlug::new("o", "r");

        assert_eq!(id_of(&api, &slug, "CI").await.unwrap(), "a.yml", "an exact name wins");
        let err = id_of(&api, &slug, "DOCS").await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("c.yml, d.yml"), "{err}");
        let err = id_of(&api, &slug, "Nightly").await.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(render(&err, Color::Never).contains("a.yml (CI)"), "{err:?}");

        // A file is taken at its word: no request says what it is called.
        let before = fake.call_count();
        assert_eq!(id_of(&api, &slug, ".forgejo/workflows/gone.yml").await.unwrap(), "gone.yml");
        assert_eq!(fake.call_count(), before);
    }

    /// Bug this prevents: every directory 404ing because the *repository* is gone, and the command
    /// cheerfully reporting "no workflows" — which sends the user looking for the wrong bug.
    #[tokio::test]
    async fn a_real_failure_is_not_reported_as_no_workflows() {
        let fake = Arc::new(
            FakeTransport::new().fallback(Canned::json(403, r#"{"message":"token has no scope"}"#)),
        );
        let e = discover(&api_for(fake), &RepoSlug::new("o", "r"), None).await.unwrap_err();
        // The classifier turns a scope-shaped 403 into `InsufficientScope`, which names the scope
        // to ask for — the point being that the error survives at all rather than being swallowed
        // into an empty list.
        assert!(matches!(e.kind(), ErrorKind::InsufficientScope { .. }), "{e:?}");
        assert_eq!(e.exit_code(), 4);
    }

    /// Every input is a string, and the run's id is asked for.
    #[tokio::test]
    async fn dispatch_posts_to_the_filename_with_string_inputs() {
        let fake = Arc::new(FakeTransport::new().on(
            "POST".parse().unwrap(),
            "/api/v1/repos/o/r/actions/workflows/ci.yml/dispatches",
            Canned::json(201, r#"{"id":12,"run_number":3,"jobs":["build"]}"#),
        ));
        let api = api_for(fake.clone());
        let inputs =
            collect_inputs(&run_args(&["environment=staging"], &["verbose=true"], None)).unwrap();
        let body = forgejo_model::DispatchWorkflowOption {
            inputs: Some(inputs),
            r#ref: "main".to_owned(),
            return_run_info: Some(true),
        };
        let started = api.workflow().dispatch("o", "r", "ci.yml", &body).await.unwrap();
        assert_eq!(started.id, 12);

        // Matched on path, not on `calls()[0]`: an assertion that depends on *arrival order* is
        // one concurrent request away from going flaky instead of failing honestly.
        let posted = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/o/r/actions/workflows/ci.yml/dispatches")
            .expect("the dispatch POST");
        let sent: Value = serde_json::from_slice(&posted.body.expect("a JSON body")).unwrap();
        // Every input is a string on the wire, `-F verbose=true` included: that is what
        // `DispatchWorkflowOption.inputs` is, and a boolean here is rejected by the server.
        assert_eq!(sent["inputs"]["environment"], "staging");
        assert_eq!(sent["inputs"]["verbose"], "true");
        assert_eq!(sent["ref"], "main");
        // Without this the server answers 204 and the typed method fails to decode a success.
        assert_eq!(sent["return_run_info"], true);
    }

    /// `--input -` is this build's spelling of `gh workflow run --json`, and it must agree with
    /// `fjo api`'s field convention: `-f`/`-F` override the JSON object key by key.
    #[test]
    fn inputs_come_from_json_and_are_overridden_by_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inputs.json");
        std::fs::write(&path, r#"{"environment":"production","count":3,"verbose":false}"#).unwrap();
        let args = run_args(&["environment=staging"], &[], Some(path.to_str().unwrap()));
        let inputs = collect_inputs(&args).unwrap();
        assert_eq!(inputs["environment"], "staging", "an explicit -f wins over --input");
        assert_eq!(inputs["count"], "3", "a JSON number becomes its string form");
        assert_eq!(inputs["verbose"], "false");
    }

    /// Bug this prevents: an array or object silently becoming `["a","b"]` in an input the
    /// workflow then reads as literal JSON.
    #[test]
    fn a_non_scalar_input_is_refused_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        std::fs::write(&path, r#"{"tags":["a","b"]}"#).unwrap();
        let e = collect_inputs(&run_args(&[], &[], Some(path.to_str().unwrap()))).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("strings"), "{e}");

        let e = collect_inputs(&run_args(&["tags[]=a"], &[], None)).unwrap_err();
        assert!(e.to_string().contains("flat name"), "{e}");
    }

    /// A workflow with no `workflow_dispatch` is not one to start by hand. Forgejo would start it.
    #[test]
    fn a_workflow_without_dispatch_is_refused_before_the_request() {
        let parsed = yaml::parse("on: push\njobs:\n  a:\n    runs-on: docker\n");
        let e = check_inputs(&parsed, &BTreeMap::new(), "ci.yml", &dispatchable()).unwrap_err();
        assert!(e.to_string().contains("workflow_dispatch"), "{e}");
    }

    /// A required input that was not given is an error naming the flag to pass, before any
    /// request. Bug this prevents: starting a run that immediately fails on an empty input.
    #[test]
    fn a_missing_required_input_names_the_flag() {
        let parsed = yaml::parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      environment:\n        required: true\n        type: choice\n        options:\n          - staging\n",
        );
        let e = check_inputs(&parsed, &BTreeMap::new(), "ci.yml", &dispatchable()).unwrap_err();
        assert!(e.to_string().contains("-f environment="), "{e}");
        assert!(e.to_string().contains("staging"), "{e}");

        let mut given = BTreeMap::new();
        given.insert("environment".to_owned(), "staging".to_owned());
        assert!(check_inputs(&parsed, &given, "ci.yml", &dispatchable()).is_ok());
        // Forgejo takes an empty value for none.
        given.insert("environment".to_owned(), String::new());
        assert!(check_inputs(&parsed, &given, "ci.yml", &dispatchable()).is_err());
    }

    /// Bug this prevents: a run started without an input that was misspelled, or with a value the
    /// file does not list, with a warning on a terminal at most: Forgejo ignores the one and takes
    /// the other. A file fjo cannot read whole is Forgejo's to judge, with a warning.
    #[test]
    fn an_input_forgejo_would_drop_or_misread_is_refused() {
        let file = |push: &str| {
            format!(
                "on:\n  push:{push}\n  workflow_dispatch:\n    inputs:\n      environment:\n        type: choice\n        \
                 options: [staging, prod]\n      force:\n        type: boolean\n"
            )
        };
        let check = |source: &str, key: &str, value: &str| {
            let given = BTreeMap::from([(key.to_owned(), value.to_owned())]);
            check_inputs(&yaml::parse(source), &given, "ci.yml", &dispatchable())
        };
        for (key, value, said) in [
            ("enviroment", "prod", "\"enviroment\" (did you mean \"environment\"?)"),
            ("Environment", "prod", "did you mean \"environment\"?"),
            (
                "region",
                "eu",
                "\"region\", which Forgejo would ignore; it declares environment, force",
            ),
            ("environment", "Prod", "\"Prod\" is not one of the values"),
            ("force", "yes", "input \"force\": true, false"),
        ] {
            let e = check(&file(""), key, value).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains(said), "{e}");
            let warned = check(&file(" *filters"), key, value).unwrap();
            assert!(warned.len() == 1 && warned[0].contains(said), "{warned:?}");
        }
        for (key, value) in [("environment", "prod"), ("force", "on"), ("environment", "")] {
            assert!(check(&file(""), key, value).unwrap().is_empty(), "{key}={value}");
        }
        // `options` under another type limit nothing, and are not said to.
        let free = "on:\n  workflow_dispatch:\n    inputs:\n      env:\n        required: true\n        options: [a]\n";
        assert!(check(free, "env", "b").unwrap().is_empty());
        let e = check(free, "env", "").unwrap_err();
        assert!(!e.to_string().contains("one of"), "{e}");
        // A trigger with no inputs drops every one of them.
        let e = check("on: workflow_dispatch\n", "a", "b").unwrap_err();
        assert!(e.to_string().contains("it declares none"), "{e}");
        // And a file whose `on:` is not read at all is not refused for having no trigger.
        assert_eq!(check("on: {workflow_dispatch: {}}\n", "a", "b").unwrap().len(), 1);
    }

    /// Bug this prevents: `check_inputs` reporting only the *first* missing required input, so a
    /// workflow wanting three of them costs three dispatches to discover — each one a request
    /// that ends in the same refusal. Every name must be in the one message.
    #[test]
    fn every_missing_required_input_is_named_at_once() {
        let parsed = yaml::parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      environment:\n        required: true\n        type: choice\n        options:\n          - staging\n      version:\n        required: true\n      notes:\n        required: false\n",
        );
        let e = check_inputs(&parsed, &BTreeMap::new(), "ci.yml", &dispatchable()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let text = e.to_string();
        assert!(text.contains("-f environment="), "{text}");
        assert!(text.contains("-f version="), "{text}");
        assert!(text.contains("staging"), "{text}");
        // An input that is not required must not be demanded.
        assert!(!text.contains("notes"), "{text}");

        // Give one of the two and only the other is still asked for.
        let mut given = BTreeMap::new();
        given.insert("environment".to_owned(), "staging".to_owned());
        let e = check_inputs(&parsed, &given, "ci.yml", &dispatchable()).unwrap_err();
        assert!(e.to_string().contains("-f version="), "{e}");
        assert!(!e.to_string().contains("-f environment="), "{e}");
    }

    /// Snapshot of `workflow list` in both modes.
    #[test]
    fn workflow_list_output_goldens() {
        use crate::output::Term;
        let entry = ContentsResponse {
            name: "ci.yml".to_owned(),
            path: ".forgejo/workflows/ci.yml".to_owned(),
            sha: "abc123".to_owned(),
            html_url: "https://git.example.org/o/r/src/branch/main/.forgejo/workflows/ci.yml"
                .to_owned(),
            r#type: "file".to_owned(),
            ..Default::default()
        };
        let parsed = yaml::parse(
            "name: CI\non:\n  push:\n  workflow_dispatch:\njobs:\n  build:\n    runs-on: docker\n",
        );
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(100), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("path,dispatch,runs_on".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Local(WORKFLOW_FIELDS),
                &term,
                |e| {
                    e.list_value(
                        Value::Array(vec![as_json(&entry, &parsed)]),
                        1,
                        Shown::truncated("workflows"),
                        |t| {
                            t.headers(["NAME", "FILE", "DISPATCH", "RUNS-ON", "EVENTS", "JOBS"]);
                            t.row([
                                parsed.display_name(&entry.path),
                                entry.name.clone(),
                                "yes".to_owned(),
                                join(&parsed.runs_on),
                                join(&parsed.events),
                                join(&parsed.jobs),
                            ]);
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    pub(super) const DIR: &str = r#"[{"name":"ci.yml","path":".forgejo/workflows/ci.yml","type":"file","html_url":"https://forge.test/o/r/src/branch/main/.forgejo/workflows/ci.yml"}]"#;
    pub(super) const CI: &str = "name: CI\non:\n  push:\n  workflow_dispatch:\n    inputs:\n      env:\n        type: choice\n        options: [staging, prod]\njobs:\n  build:\n    runs-on: ubuntu-latest\n";

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, the text view,
    /// and the leaves that print no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/contents/.forgejo/workflows",
            Canned::json(200, DIR),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/contents/.github/workflows",
            Canned::json(404, r#"{"message":"not found"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/raw/.forgejo/workflows/ci.yml",
            Canned::text(200, CI),
        );
        let fake = t::on(fake, "POST", "/o/r/actions/disable", t::empty());
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#),
        );
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/actions/workflows/ci.yml/dispatches",
            Canned::json(200, r#"{"id":77,"run_number":12,"jobs":["build"]}"#),
        );
        let fake = [".forgejo", ".gitea", ".github"].into_iter().fold(fake, |fake, dir| {
            let path = format!("/api/v1/repos/o/none/contents/{dir}/workflows");
            t::on(fake, "GET", &path, Canned::json(200, "[]"))
        });

        let runs: [&[&str]; 15] = [
            &["workflow", "list"],
            &["workflow", "list", "--json", "name,dispatch"],
            &["workflow", "list", "--jq", ".[].path"],
            &["workflow", "list", "--json"],
            &["workflow", "list", "-R", "o/none"],
            &["workflow", "list", "-R", "o/none", "--json", "name"],
            &["workflow", "view", "ci.yml"],
            &["workflow", "view", "ci.yml", "--json", "name,dispatch"],
            &["workflow", "view", "ci.yml", "--yaml"],
            &["workflow", "view", "ci.yml", "--yaml", "--json"],
            &["workflow", "view", "ci.yml", "--yaml", "--jq", "."],
            &["workflow", "run", "ci.yml", "--ref", "main", "-f", "env=prod", "--json", "id"],
            &["workflow", "disable", "ci.yml"],
            &["workflow", "disable", "ci.yml", "--json"],
            &["workflow", "disable", "ci.yml", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}

#[cfg(test)]
mod start_tests {
    //! `workflow run`: what is asked for, what a name reaches, and how a followed run ends.

    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::output_contract::{CI, DIR};
    use super::*;
    use crate::cmd::support::testing as t;

    /// What each input is asked with: its name, so a test sees who was asked for.
    fn asked_for(declared: &[yaml::Input], given: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut inputs: BTreeMap<String, String> =
            given.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let answer =
            |i: &yaml::Input| Ok(if i.name == "skipped" { "" } else { "typed" }.to_owned());
        prompt_inputs(declared, &mut inputs, answer).unwrap();
        inputs
    }

    /// Bug this prevents: an input whose default the file declares asked for, or sent as this
    /// scanner read it, in place of what Forgejo reads; and one the command line gave asked again.
    #[test]
    fn only_inputs_without_a_value_or_a_default_are_asked_for() {
        let parsed = yaml::parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      env:\n        required: true\n      \
             note:\n        type: string\n      level:\n        required: true\n        \
             default: |\n          warn\n      skipped:\n        type: string\n",
        );
        let declared = parsed.dispatch.clone().unwrap();
        let names = |m: BTreeMap<String, String>| m.into_keys().collect::<Vec<_>>();
        assert_eq!(names(asked_for(&declared, &[])), ["env", "note"]);
        let some = asked_for(&declared, &[("env", "prod")]);
        assert_eq!(some, BTreeMap::from([("env".to_owned(), "prod".to_owned())]));
        // And one with a default is not missing where nothing can be asked.
        let given = BTreeMap::from([("env".to_owned(), "prod".to_owned())]);
        check_inputs(&parsed, &given, "ci.yml", &Command::new("workflow list")).unwrap();
    }

    /// `o/r` with `ci.yml` named CI, whose dispatch starts run 77, which goes through `statuses`.
    fn started(statuses: &[&str]) -> Arc<FakeTransport> {
        let get = |path: &str| format!("/api/v1/repos/o/r/{path}");
        let run = |s: &&str| {
            if *s == "down" {
                return Canned::json(502, r#"{"message":"bad gateway"}"#);
            }
            let run = format!(
                r#"{{"id":77,"index_in_repo":12,"workflow_id":"ci.yml","status":"{s}","title":"T","prettyref":"main"}}"#
            );
            Canned::json(200, run)
        };
        let job = r#"{"id":901,"run_id":77,"name":"build","status":"success","task_id":5}"#;
        let log = "2026-09-10T12:00:00.0000000Z hello\n";
        let listed = r#"{"total_count":1,"workflow_runs":[{"id":77,"status":"failure","title":"T","prettyref":"main"}]}"#;
        let fake = t::on(
            t::transport(),
            "GET",
            &get("contents/.forgejo/workflows"),
            Canned::json(200, DIR),
        );
        let fake = t::on(fake, "GET", &get("raw/.forgejo/workflows/ci.yml"), Canned::text(200, CI));
        let fake = t::on(
            fake,
            "POST",
            &get("actions/workflows/ci.yml/dispatches"),
            Canned::json(201, r#"{"id":77,"run_number":12,"jobs":["build"]}"#),
        );
        let fake = fake.on_sequence(
            t::method("GET"),
            &get("actions/runs/77"),
            statuses.iter().map(run).collect(),
        );
        let fake = t::on(fake, "GET", &get("actions/runs"), Canned::json(200, listed));
        let fake =
            t::on(fake, "GET", &get("actions/runs/77/jobs"), Canned::json(200, format!("[{job}]")));
        let fake = t::on(fake, "GET", &get("actions/jobs/901"), Canned::json(200, job));
        Arc::new(t::on(fake, "GET", &get("actions/jobs/901/logs"), Canned::text(200, log)))
    }

    /// Bug this prevents: a run started by its name that failed, or that has not ended, read as a
    /// success because its logs were printed. The logs alone are on stdout.
    #[test]
    fn a_followed_run_answers_with_how_it_ended() {
        for (statuses, more, code) in [
            (&["success"][..], &[][..], 0),
            (&["failure"], &[], 1),
            (&["cancelled"], &[], 1),
            // The logs are printed, and the server is restarting as their run is read.
            (&["down", "failure"], &["-i", "1"], 1),
            (&["down"], &["--timeout", "1", "-i", "1"], 8),
            (&["running"], &["--timeout", "1", "-i", "1"], 8),
        ] {
            let argv = [&["workflow", "run", "ci", "--ref", "main", "--follow"][..], more].concat();
            let (result, out) = t::run_captured(&argv, started(statuses), t::checkout);
            assert_eq!(out, "hello\n", "{statuses:?}");
            let e = result.err();
            assert_eq!(e.as_ref().map_or(0, Error::exit_code), code, "{statuses:?}: {e:?}");
            if code == 8 {
                let said = e.unwrap().to_string();
                assert!(said.contains("run 77"), "{said}");
            }
        }
        let argv = ["workflow", "run", "ci.yml", "--follow", "--json", "id"];
        let fake = started(&["success"]);
        t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap_err();
        assert!(t::requests(&fake).is_empty(), "refused before anything is started");
        // A dry run starts nothing, and waits for nothing.
        let argv = ["workflow", "run", "ci.yml", "--ref", "main", "--follow", "--dry-run"];
        let fake = started(&["running"]);
        let _withheld = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        let sent = t::requests(&fake);
        assert!(!sent.iter().any(|r| r.contains("/actions/")), "{sent:?}");
    }

    /// `view`, `disable` and `run` take the name the web UI shows; a name nothing has starts
    /// nothing, where a file that cannot be found is left to the server.
    #[test]
    fn a_name_reaches_every_verb() {
        let run = |argv: &[&str]| {
            let fake = started(&["success"]);
            let (result, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            (result, out, t::requests(&fake))
        };
        let (result, out, _) = run(&["workflow", "view", "CI", "--ref", "v1.0"]);
        result.unwrap();
        assert!(out.contains("workflow run ci.yml --host forge.test -R o/r --ref v1.0"), "{out}");
        assert!(out.contains("run 77") && out.contains("failure · T · main"), "{out}");
        let (result, _, sent) = run(&["workflow", "run", "Deploy", "--ref", "main"]);
        assert_eq!(result.unwrap_err().exit_code(), 5);
        assert!(!sent.iter().any(|r| r.starts_with("POST")), "{sent:?}");
        // A script reads the workflow alone, without the request its runs cost.
        let (_, _, sent) = run(&["workflow", "view", "CI", "--json", "name"]);
        assert!(!sent.iter().any(|r| r.ends_with("/actions/runs")), "{sent:?}");
    }
}
