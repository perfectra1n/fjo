//! What `--dry-run` prints when the command is done.
//!
//! The mechanism lives in [`forgejo_core::dry_run`] and the per-invocation state in
//! [`crate::session`]; this module only turns the log into text or JSON. It runs from
//! [`crate::exit::report`], after the command returns, because the command stops at the first
//! withheld write and has no chance to print anything itself.

use std::io::Write;

use forgejo_core::dry_run::{Withheld, WithheldBody};
use forgejo_core::error::Result;
use serde_json::{Value, json};

use crate::output::{
    Dest, Filter, Term, jq, open_report_file, process_stdout, rendered, write_json,
};
use crate::session::{DryRun, Report};

/// How the command ended, as far as its report is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It finished: whatever it would have written, the report lists.
    Completed,
    /// It stopped at a withheld write. What it would have gone on to do depends on the answer to
    /// that write, so nobody knows, and the report says that more may follow.
    Stopped,
    /// It failed on its own account (a read that 404ed, a bad argument).
    Failed,
}

/// Write the report for `dry_run` where the invocation's output goes: `--output`'s file when one
/// was given (plain, as for any other output written to a file), else stdout.
///
/// The text report is printed whenever something was withheld; a command that wrote nothing has
/// said everything in its own output, and `--output` is not truncated.
///
/// The JSON report is the whole of stdout in its mode. For a command that completed it is
/// **always** printed, `{"dry_run":true,"requests":[]}` included, and its `--jq` always runs.
/// For one that failed it is printed when something was withheld before the failure, marked
/// `"partial": true` — those writes are real information — and not at all when nothing was: an
/// empty report there would read as "nothing to do". The error, on stderr, decides the exit code
/// either way.
pub fn write_report_to_dest(dry_run: &DryRun, outcome: Outcome) -> Result<()> {
    let withheld_any = !dry_run.log().entries().is_empty();
    let print = match dry_run.report() {
        Report::Text => withheld_any,
        Report::Json { .. } => outcome != Outcome::Failed || withheld_any,
    };
    if !print {
        return Ok(());
    }
    match dry_run.dest() {
        Dest::Stdout => {
            write_report(dry_run, outcome, &Term::detect_stdout(), &mut process_stdout())
        }
        Dest::File(path) => {
            // Rendered first: a `--jq` that fails on the report leaves the file as it was.
            let report = rendered(|out| write_report(dry_run, outcome, &Term::piped(), out))?;
            Ok(open_report_file(path)?.write_all(&report)?)
        }
    }
}

/// Write the report for `dry_run` to `out`: as text, one block per withheld write, or as JSON,
/// which is written even when nothing was withheld and carries `"partial": true` when the
/// command failed (see [`write_report_to_dest`]).
///
/// Either form says when the command stopped at a withheld write, since the steps after one (a
/// comment on the issue just created, the push after the fork) are not in the list: the text
/// ends with a line saying so, and the JSON has `"stopped_at_write": true`.
pub fn write_report(
    dry_run: &DryRun,
    outcome: Outcome,
    term: &Term,
    out: &mut impl Write,
) -> Result<()> {
    let entries = dry_run.log().entries();
    let document = || {
        let mut v = to_json(&entries);
        v["stopped_at_write"] = Value::Bool(outcome == Outcome::Stopped);
        if outcome == Outcome::Failed {
            v["partial"] = Value::Bool(true);
        }
        v
    };
    match dry_run.report() {
        Report::Text => {
            for entry in &entries {
                write_text(entry, out)?;
            }
            if outcome == Outcome::Stopped {
                writeln!(out, "{}", stopped_line(entries.len()))?;
            }
        }
        Report::Json { jq: None } => write_json(&document(), term, out)?,
        Report::Json { jq: Some(expr) } => {
            let results = Filter::compile(expr)?.run(&document())?;
            jq::write_results(&results, term, out)?;
        }
    }
    out.flush()?;
    Ok(())
}

/// The last line of a text report whose command stopped at a write. A command that works
/// through several independent targets stops once for each, and lists them all.
fn stopped_line(writes: usize) -> &'static str {
    if writes > 1 {
        "Dry run: stopped at these writes; any later steps that depend on them are not shown"
    } else {
        "Dry run: stopped at the first write; any later steps are not shown"
    }
}

fn write_text(entry: &Withheld, out: &mut impl Write) -> std::io::Result<()> {
    match entry {
        Withheld::Request(r) => {
            writeln!(out, "Dry run: would send {} {}", r.method, r.url)?;
            r.body.lines().iter().try_for_each(|line| writeln!(out, "  {line}"))
        }
        Withheld::Command(c) => writeln!(out, "Dry run: would run {c}"),
        other => writeln!(out, "Dry run: would {other}"),
    }
}

/// `{"dry_run":true,"requests":[…]}`, to which [`write_report`] adds how the command ended: a request is `{method,url,body?}`, a command is
/// `{command}`.
pub fn to_json(entries: &[Withheld]) -> Value {
    let requests: Vec<Value> = entries
        .iter()
        .map(|entry| match entry {
            Withheld::Request(r) => {
                let mut v = json!({ "method": r.method.as_str(), "url": r.url });
                if let Some(body) = body_json(&r.body) {
                    v["body"] = body;
                }
                v
            }
            Withheld::Command(c) => json!({ "command": c.to_string() }),
            other => json!({ "command": other.to_string() }),
        })
        .collect();
    json!({ "dry_run": true, "requests": requests })
}

fn body_json(body: &WithheldBody) -> Option<Value> {
    match body {
        WithheldBody::None => None,
        WithheldBody::Json(v) => Some(v.clone()),
        // `[[key, value], …]`, not an object: a form may repeat a key (`labels=1&labels=2`),
        // and an object would keep only the last.
        WithheldBody::Form(pairs) => {
            Some(Value::Array(pairs.iter().map(|(k, v)| json!([k, v])).collect()))
        }
        WithheldBody::Described(text) => Some(Value::String(text.clone())),
        other => Some(Value::String(format!("{other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::global::GlobalOpts;
    use forgejo_core::dry_run::{WithheldCommand, WithheldRequest};
    use forgejo_core::http::Method;

    fn sample(globals: &GlobalOpts) -> DryRun {
        crate::session::begin(globals);
        let dr = crate::session::dry_run().expect("a dry run");
        let log = dr.log();
        log.withhold(Withheld::Request(WithheldRequest {
            method: Method::POST,
            url: "https://forge.test/api/v1/repos/o/r/issues".into(),
            body: WithheldBody::Json(json!({"title": "x", "labels": [3]})),
        }));
        log.withhold(Withheld::Command(WithheldCommand {
            program: "git".into(),
            dir: None,
            args: vec!["push".into(), "origin".into(), "HEAD:refs/for/main/t".into()],
        }));
        dr
    }

    /// Through `validate`, as `main` does: that is where `--json` becomes the report format.
    fn render(globals: &GlobalOpts) -> String {
        let mut globals = globals.clone();
        globals.validate(crate::global::Effect::MayWrite).unwrap();
        let dr = sample(&globals);
        let mut buf = Vec::new();
        write_report(&dr, Outcome::Completed, &Term::piped(), &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn the_text_report_names_each_write_and_shows_its_body() {
        let text = render(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        insta::assert_snapshot!(text, @r#"
        Dry run: would send POST https://forge.test/api/v1/repos/o/r/issues
          {
            "title": "x",
            "labels": [
              3
            ]
          }
        Dry run: would run git push origin HEAD:refs/for/main/t
        "#);
    }

    #[test]
    fn json_or_jq_asks_for_the_json_report() {
        let text = render(&GlobalOpts {
            dry_run: true,
            json: Some(String::new()),
            ..GlobalOpts::default()
        });
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["requests"][0]["method"], "POST");
        assert_eq!(v["requests"][0]["body"]["title"], "x");
        assert_eq!(v["requests"][1]["command"], "git push origin HEAD:refs/for/main/t");

        let text = render(&GlobalOpts {
            dry_run: true,
            jq: Some(".requests[].method // empty".into()),
            ..GlobalOpts::default()
        });
        assert_eq!(text, "POST\n");
    }

    /// Bug this prevents: a form that repeats a key losing all but one value in the JSON report.
    #[test]
    fn a_form_keeps_every_field_in_the_json_report() {
        let form =
            WithheldBody::Form(vec![("labels".into(), "1".into()), ("labels".into(), "2".into())]);
        assert_eq!(body_json(&form), Some(json!([["labels", "1"], ["labels", "2"]])));
    }

    #[test]
    fn nothing_withheld_prints_no_text_report() {
        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        let dr = crate::session::dry_run().unwrap();
        let mut buf = Vec::new();
        write_report(&dr, Outcome::Completed, &Term::piped(), &mut buf).unwrap();
        assert!(buf.is_empty());
    }

    /// Bug this prevents: `fjo issue pin 4 --dry-run --json` on an issue already pinned printing
    /// nothing — or the command's own output — where a script expects the report. The JSON report
    /// is stdout's whole content in that mode, so it is there even when it is empty, and its
    /// `--jq` runs, failing loudly when it is broken.
    #[test]
    fn the_json_report_is_printed_even_when_empty_and_its_jq_always_runs() {
        let begin = |jq: Option<&str>| {
            crate::session::begin(&GlobalOpts {
                dry_run: true,
                report: Report::Json { jq: jq.map(str::to_owned) },
                ..GlobalOpts::default()
            });
            crate::session::dry_run().unwrap()
        };
        let mut buf = Vec::new();
        write_report(&begin(None), Outcome::Completed, &Term::piped(), &mut buf).unwrap();
        let v: Value = serde_json::from_slice(&buf).expect("JSON");
        assert_eq!(v, json!({"dry_run": true, "requests": [], "stopped_at_write": false}));

        let e = write_report(
            &begin(Some(".bad[")),
            Outcome::Completed,
            &Term::piped(),
            &mut Vec::new(),
        );
        assert!(e.is_err(), "a broken --jq fails even with nothing withheld");
        crate::session::begin(&GlobalOpts::default());
    }

    /// Bug this prevents: a dry run whose `--jq` fails on the report emptying `--output`'s file.
    #[test]
    fn a_jq_that_fails_on_the_report_leaves_the_output_file_alone() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("out");
        std::fs::write(&path, "before").expect("written");
        let dr = sample(&GlobalOpts {
            dry_run: true,
            report: Report::Json { jq: Some(".dry_run.nope".into()) },
            output: Some(path.clone()),
            ..GlobalOpts::default()
        });
        assert!(write_report_to_dest(&dr, Outcome::Completed).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
        crate::session::begin(&GlobalOpts::default());
    }

    /// Bug this prevents: `fjo pr create --dry-run` showing one request and no hint that the real
    /// command goes on to set labels and reviewers, so a reader takes the first step for the
    /// whole of it.
    #[test]
    fn a_report_that_stops_at_a_write_says_so() {
        let write = |globals: GlobalOpts, keep: usize| {
            crate::session::begin(&globals);
            let dr = crate::session::dry_run().unwrap();
            for args in ["push", "pull"].iter().take(keep) {
                dr.log().withhold(Withheld::Command(WithheldCommand {
                    program: "git".into(),
                    dir: None,
                    args: vec![(*args).into()],
                }));
            }
            let mut buf = Vec::new();
            write_report(&dr, Outcome::Stopped, &Term::piped(), &mut buf).unwrap();
            crate::session::begin(&GlobalOpts::default());
            String::from_utf8(buf).unwrap()
        };
        let text = GlobalOpts { dry_run: true, ..GlobalOpts::default() };
        assert_eq!(
            write(text.clone(), 1),
            "Dry run: would run git push\n\
             Dry run: stopped at the first write; any later steps are not shown\n"
        );
        assert!(write(text, 2).contains("stopped at these writes"));
        let json = GlobalOpts {
            dry_run: true,
            report: Report::Json { jq: None },
            ..GlobalOpts::default()
        };
        let v: Value = serde_json::from_str(&write(json, 1)).unwrap();
        assert_eq!(v["stopped_at_write"], true);
        assert!(v.get("partial").is_none(), "stopping is not failing");
    }

    /// Bug this prevents: a command that withheld writes and then failed printing nothing,
    /// losing the writes it would have made. They are reported, marked partial; with nothing
    /// withheld a failure still prints no report.
    #[test]
    fn a_failed_run_reports_what_it_withheld_as_partial() {
        let globals = GlobalOpts {
            dry_run: true,
            report: Report::Json { jq: None },
            ..GlobalOpts::default()
        };
        let dr = sample(&globals);
        let mut buf = Vec::new();
        write_report(&dr, Outcome::Failed, &Term::piped(), &mut buf).unwrap();
        let v: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v["partial"], true);
        assert_eq!(v["requests"].as_array().map(Vec::len), Some(2));
        let mut buf = Vec::new();
        write_report(&dr, Outcome::Completed, &Term::piped(), &mut buf).unwrap();
        let v: Value = serde_json::from_slice(&buf).unwrap();
        assert!(v.get("partial").is_none(), "a completed run is not partial");
        crate::session::begin(&GlobalOpts::default());
    }
}
