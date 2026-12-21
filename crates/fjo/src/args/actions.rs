//! The vocabulary Forgejo Actions reports runs and jobs in, and `run list --status`.
//!
//! Forgejo has one word for a run or a job, its `status`, and no separate conclusion: where it is
//! in its life while it has not ended (`waiting`, `running`, `blocked`), how it ended afterwards
//! (`success`, `failure`, `cancelled`, `skipped`). It arrives as a string in the generated models;
//! [`ActionsOutcome`] reads it into a [`RunStatus`], so `run`, `ci` and their tests share one
//! definition of "finished", "queued" and "failed".

use clap::ValueEnum;
use forgejo_model::{ActionRun, ActionRunJob};

/// A run's or a job's status: the words of Forgejo's `models/actions/status.go`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    /// Forgejo's own zero value: nothing has been recorded yet.
    Unknown,
    /// Waiting for a runner to pick it up.
    Waiting,
    Running,
    /// Held back by something other than a runner: an unmet `needs:`, an approval.
    Blocked,
    Success,
    Failure,
    Cancelled,
    Skipped,
    /// A status this build does not know.
    Other(String),
}

impl RunStatus {
    /// It has reached an end state, which nothing but a rerun changes.
    ///
    /// A run reads `failure` as soon as one of its jobs does, while others may still be running;
    /// that is an end too, since no later job can turn it green.
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Success | Self::Failure | Self::Cancelled | Self::Skipped)
    }

    /// Nothing has picked it up yet: the state a missing runner label produces. `blocked` counts,
    /// because it is still not moving and still worth a diagnosis.
    pub fn is_queued(&self) -> bool {
        matches!(self, Self::Waiting | Self::Blocked | Self::Unknown)
    }

    /// It ended badly: `failure` or `cancelled`. The one definition, used for a run's verdict,
    /// for `--exit-status`, and for which jobs `--failed` means.
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failure | Self::Cancelled)
    }

    /// What it answers to "did it pass": [`Verdict`].
    pub fn verdict(&self) -> Verdict {
        match self {
            Self::Failure | Self::Cancelled => Verdict::Failed,
            Self::Success | Self::Skipped => Verdict::Passed,
            Self::Unknown | Self::Waiting | Self::Running | Self::Blocked | Self::Other(_) => {
                Verdict::Pending
            }
        }
    }
}

impl From<&str> for RunStatus {
    fn from(s: &str) -> Self {
        match s {
            "unknown" => Self::Unknown,
            "waiting" => Self::Waiting,
            "running" => Self::Running,
            "blocked" => Self::Blocked,
            "success" => Self::Success,
            "failure" => Self::Failure,
            "cancelled" => Self::Cancelled,
            "skipped" => Self::Skipped,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// What a run's status answers to "did it pass", in the order `fjo ci` lists runs: what needs
/// attention first. The one rule behind `fjo ci`'s exit code and `run view|watch --exit-status`,
/// so the two cannot disagree about a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    /// Ended with `failure` or `cancelled`.
    Failed,
    /// Not ended: `waiting`, `running`, `blocked` or `unknown`. So is a status this build does
    /// not know: a script asking "did it pass" must not hear yes for an answer nobody can read.
    Pending,
    /// Ended with `success`, or with `skipped`, which blocks nothing.
    Passed,
}

/// A run or a job, whose status is read as a [`RunStatus`].
pub trait ActionsOutcome {
    /// Where it is in its life, or how it ended.
    fn run_status(&self) -> RunStatus;

    /// What it answers to "did it pass": [`Verdict`].
    fn verdict(&self) -> Verdict {
        self.run_status().verdict()
    }
}

impl ActionsOutcome for ActionRun {
    fn run_status(&self) -> RunStatus {
        RunStatus::from(self.status.as_str())
    }
}

impl ActionsOutcome for ActionRunJob {
    fn run_status(&self) -> RunStatus {
        RunStatus::from(self.status.as_str())
    }
}

/// What `run list --status` takes: the statuses the runs endpoint accepts.
///
/// Forgejo answers any other word with a 400 (`unknown status: …`), so the list is the server's
/// and the flag rejects other words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunStatusFilter {
    Unknown,
    Waiting,
    Running,
    Success,
    Failure,
    Cancelled,
    Skipped,
    Blocked,
}

impl RunStatusFilter {
    /// The `status` query value.
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::Blocked => "blocked",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every status Forgejo documents lands in exactly one bucket. Bug this prevents: `waiting`
    /// (no runner has it yet), `blocked` (an unmet `needs:`) or a status this build does not know
    /// reading as passed, so `fjo ci` exits 0 for CI that has not run.
    #[test]
    fn every_status_has_one_verdict_and_an_unknown_one_is_no_pass() {
        for (status, verdict) in [
            ("failure", Verdict::Failed),
            ("cancelled", Verdict::Failed),
            ("waiting", Verdict::Pending),
            ("running", Verdict::Pending),
            ("blocked", Verdict::Pending),
            ("unknown", Verdict::Pending),
            ("something-new", Verdict::Pending),
            ("", Verdict::Pending),
            ("success", Verdict::Passed),
            ("skipped", Verdict::Passed),
        ] {
            let read = RunStatus::from(status);
            assert_eq!(read.verdict(), verdict, "{status}");
            assert_eq!(read.is_finished(), verdict != Verdict::Pending, "{status}");
            assert_eq!(read.is_failure(), verdict == Verdict::Failed, "{status}");
        }
        assert!(Verdict::Failed < Verdict::Pending && Verdict::Pending < Verdict::Passed);
    }

    #[test]
    fn what_no_runner_has_picked_up_is_queued() {
        for (status, queued) in
            [("waiting", true), ("blocked", true), ("unknown", true), ("running", false)]
        {
            assert_eq!(RunStatus::from(status).is_queued(), queued, "{status}");
        }
    }

    /// The flag's words are the query's, and each is one `RunStatus` knows.
    #[test]
    fn the_status_filter_sends_the_word_it_is_spelled_with() {
        for f in RunStatusFilter::value_variants() {
            let shown = f.to_possible_value().expect("no variant is hidden");
            assert_eq!(shown.get_name(), f.as_query());
            assert!(!matches!(RunStatus::from(f.as_query()), RunStatus::Other(_)), "{f:?}");
        }
    }
}
