//! What every wait on a run shares: its clock, how long one request may take, and the report when
//! time is up. `run watch`, `run logs --follow` and `workflow run --follow` wait through it.

use std::time::Duration;

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::{Bounded, bound_requests};

use crate::cmd::support::{Interval, Outage, Tick, Ticker, Timeout};

/// The least time one request of a poll is given, however often it polls: a slow instance still
/// answers a wait with a short interval, and a long log arrives whole.
const MIN_REQUEST_TIME: Duration = Duration::from_secs(60);

/// How far past `--timeout` a poll that has started may run before its requests give up.
const DEADLINE_GRACE: Duration = Duration::from_secs(10);

/// A wait under way.
pub(crate) struct Wait<'a> {
    pub(super) api: &'a Api,
    pub(super) here: &'a RepoContext,
    interval: Interval,
    timeout: Timeout,
    ticker: Ticker,
    /// The client has no whole-request timeout, so a server that never answers would hang the
    /// wait past any deadline: each request is bounded for as long as the wait lasts.
    _bounded: Bounded,
}

impl<'a> Wait<'a> {
    /// Start the clock. A usage error in a dry run, which has nothing to wait for.
    pub(crate) fn start(
        api: &'a Api,
        here: &'a RepoContext,
        interval: Interval,
        timeout: Option<Timeout>,
    ) -> Result<Self> {
        let timeout = timeout.unwrap_or(Timeout::NEVER);
        let ticker = Ticker::start(interval, timeout)?;
        let each = interval.get().saturating_mul(2).max(MIN_REQUEST_TIME);
        let until = ticker.deadline().and_then(|d| d.checked_add(DEADLINE_GRACE));
        let _bounded = bound_requests(each, until);
        Ok(Self { api, here, interval, timeout, ticker, _bounded })
    }

    /// The failures in a row of one route this wait polls. One for each route: reads of another
    /// that succeed in between must not excuse one that keeps failing.
    pub(super) fn outage(&self) -> Outage {
        Outage::every(self.interval)
    }

    /// Sleep until the next poll is due, and no sooner than any of `outages` was asked to wait.
    pub(super) async fn next(&mut self, outages: &[&Outage]) -> Tick {
        self.ticker.next(outages.iter().filter_map(|o| o.asked_to_wait()).max()).await
    }

    /// `command` with the interval and the deadline this wait was given. `usual` is the interval
    /// it has without the flag.
    pub(super) fn again(&self, command: Command, usual: &str) -> Command {
        let command = match self.interval.to_string() {
            i if usual == i => command,
            i => command.flag_value("-i", &i),
        };
        command.flag_value("--timeout", &self.timeout.to_string())
    }

    /// Time is up: exit 8, naming the command that resumes the wait and, when the last look at
    /// `what` failed, why. A wait that ends in an outage saw nothing succeed.
    pub(super) fn still_pending(
        &self,
        what: String,
        failed: Option<Error>,
        resume: Command,
    ) -> Error {
        Error::new(ErrorKind::StillPending {
            what,
            waited: self.ticker.waited(),
            failed: failed.map(|e| e.to_string()),
            resume,
        })
    }
}
