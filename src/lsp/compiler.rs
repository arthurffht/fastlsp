//! Runs the Rust compiler through `rust-analyzer` and tells whether it has covered an edit.
//!
//! `rust-analyzer` answers requests for diagnostics from its own analysis, which lacks most of
//! what the compiler finds, such as borrow errors. Those only arrive once a `cargo check` that
//! started after the edit has ended. The server starts one on request and announces its start
//! and its end, but it announces a cancelled run exactly like a finished one, and it drops
//! compiler errors that do not point into a file it knows.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use crate::error::{FastLspError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::readiness::{QueryScope, ServerHealth};
use crate::lsp::verdict::Verdict;

/// Name in the `initialize` response of the server this module is about.
pub(crate) const RUST_ANALYZER: &str = "rust-analyzer";

/// Notification that starts a run for every workspace, after cancelling the current one.
const RUN_COMPILER: &str = "rust-analyzer/runFlycheck";

/// Request that loads the project again.
const RELOAD_PROJECT: &str = "rust-analyzer/reloadWorkspace";

/// Progress tokens of compiler runs, followed by the number of the workspace.
const RUN_TOKEN_PREFIX: &str = "rust-analyzer/flycheck/";

/// Makes `rust-analyzer` log the messages of the compiler, including those that it drops.
pub(crate) const LOG_ENV: (&str, &str) = ("RA_LOG", "error,rust_analyzer::flycheck=trace");

/// Time for a requested run to begin. It normally takes a tenth of a second.
const START_LIMIT: Duration = Duration::from_secs(8);

/// Runs started for other reasons are over once none has begun for this long.
const QUIET_PERIOD: Duration = Duration::from_millis(500);

/// Time for the log to catch up with the messages of the server.
const LOG_LIMIT: Duration = Duration::from_millis(500);

/// Begin of the server status when Cargo could not even start checking.
const START_FAILURE: &str = "cargo check failed";

/// Messages of the compiler that only sum up others.
const SUMMARIES: [&str; 4] = [
    "aborting due to",
    "For more information about",
    "Some errors have detailed explanations",
    "could not compile",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RunCount {
    begun: u64,
    active: bool,
}

/// Compiler runs announced by `$/progress`, by token.
#[derive(Debug, Clone, Default)]
pub struct CompilerRuns {
    by_token: HashMap<String, RunCount>,
    changed_at: Option<Instant>,
}

impl CompilerRuns {
    /// Processes the progress of `token`, if it belongs to a compiler run.
    pub(crate) fn on_progress(&mut self, token: &str, kind: &str) {
        if !token.starts_with(RUN_TOKEN_PREFIX) {
            return;
        }
        match kind {
            "begin" => {
                let run = self.by_token.entry(token.to_string()).or_default();
                run.begun += 1;
                run.active = true;
            }
            "end" => {
                if let Some(run) = self.by_token.get_mut(token) {
                    run.active = false;
                }
            }
            _ => return,
        }
        self.changed_at = Some(Instant::now());
    }

    fn is_active(&self) -> bool {
        self.by_token.values().any(|run| run.active)
    }

    /// Returns true once every workspace has begun a run that `before` does not contain.
    fn have_begun_since(&self, before: &Self) -> bool {
        !self.by_token.is_empty()
            && self.by_token.iter().all(|(token, run)| {
                let earlier = before.by_token.get(token).map_or(0, |run| run.begun);
                run.begun > earlier
            })
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// What the log says about the latest compiler run.
#[derive(Debug, Default)]
pub(crate) struct CompilerLog {
    /// The server writes a log that this understands.
    seen: bool,
    running: bool,
    messages: Vec<String>,
}

impl CompilerLog {
    pub(crate) fn on_line(&mut self, line: &str) {
        if line.contains("did restart flycheck") {
            self.seen = true;
            self.running = true;
            self.messages.clear();
        } else if line.contains("flycheck finished") {
            self.running = false;
        } else if let Some((_, rest)) = line.split_once("diagnostic received flycheck_id=") {
            let message = rest.split_once(' ').map_or("", |(_, message)| message);
            // The rest of a message with several lines is on lines of its own.
            let message = message
                .rsplit_once(" package_id=")
                .map_or(message, |(message, _)| message)
                .trim();
            let sums_up = SUMMARIES.iter().any(|start| message.starts_with(start))
                || message.ends_with("warning emitted")
                || message.ends_with("warnings emitted");
            if !message.is_empty() && !sums_up {
                self.messages.push(message.to_string());
            }
        }
    }
}

/// What is known about the runs of a session. Locked while waiting for one, so that concurrent
/// requests share it instead of cancelling each other's.
#[derive(Debug, Default)]
pub(crate) struct CompilerState {
    /// When the latest run that ended properly was requested.
    covered: Option<(Instant, Verdict)>,
    /// Value of the loading counter for which no other run can be pending.
    settled_generation: Option<u64>,
}

pub(crate) type SharedCompilerState = AsyncMutex<CompilerState>;

enum RunEnd {
    Ended,
    /// The project was loaded again, which drops runs without a word.
    Reloaded,
    NotStarted,
    StillRunning,
}

impl LspClient {
    /// Runs the compiler unless a run requested after `needed_since` has already ended, and
    /// waits for it. The result is complete if the compiler has seen the files as they were at
    /// `needed_since` or later, and everything it said has been stored.
    pub(crate) async fn run_compiler(
        &self,
        needed_since: Instant,
        deadline: Instant,
    ) -> Result<Verdict> {
        let still_running = || Verdict::partial("the compiler is still running, retry in a moment");
        let left = || deadline.saturating_duration_since(Instant::now());

        let Ok(mut state) = timeout(left(), self.compiler_state().lock()).await else {
            return Ok(still_running());
        };
        if let Some((_, verdict)) = state.covered.as_ref().filter(|(at, _)| *at >= needed_since) {
            return Ok(verdict.clone());
        }
        let still_loading = || Verdict::partial("rust-analyzer is still loading the project");
        // Loading may start only once the server has handled the latest changes.
        if !self.wait_for_barrier(left()).await? {
            return Ok(still_loading());
        }
        let mut reloaded = false;
        loop {
            if !self.wait_until_loaded(QueryScope::File, deadline).await? {
                return Ok(still_loading());
            }
            let before = self.progress();
            if let Some((ServerHealth::Error, message)) = before.health() {
                if std::mem::replace(&mut reloaded, true) {
                    return Ok(Verdict::unavailable(message));
                }
                // The cause may be gone without the server knowing, such as a missing toolchain.
                let _ = self.request(RELOAD_PROJECT, Value::Null).await;
                if !self.wait_for_barrier(left()).await? {
                    return Ok(still_loading());
                }
                continue;
            }
            let generation = before.generation();
            // Left empty if this request is cancelled while its run goes on.
            let settled = state.settled_generation.take() == Some(generation);
            if !settled {
                self.forget_compiler_runs();
            }
            let known_runs = self.progress().compiler_runs().clone();

            let requested_at = Instant::now();
            self.notify(RUN_COMPILER, json!({ "textDocument": null }))
                .await?;
            match self.wait_for_run(&known_runs, generation, deadline).await? {
                RunEnd::Ended => {}
                RunEnd::Reloaded => continue,
                RunEnd::NotStarted => {
                    return Ok(self
                        .health_verdict()
                        .unwrap_or_else(|| Verdict::partial("the compiler did not start")))
                }
                RunEnd::StillRunning => return Ok(still_running()),
            }
            // The server sends the results of the run, and why it failed, after its end.
            if !self.wait_for_barrier(left()).await? {
                return Ok(still_running());
            }
            if !settled {
                // This may have been the end of an earlier run, cancelled by the request.
                if !self.wait_until_quiet(deadline).await? {
                    return Ok(still_running());
                }
                if self.progress().generation() == generation {
                    state.settled_generation = Some(generation);
                }
                continue;
            }
            if self.progress().generation() != generation {
                continue;
            }
            state.settled_generation = Some(generation);

            let verdict = match self.health_verdict() {
                Some(verdict) => verdict,
                None => match self.unlocated_message().await? {
                    Some(message) => Verdict::partial(format!(
                        "the compiler reports a problem without a location in the project: {message}"
                    )),
                    None => Verdict::complete(),
                },
            };
            state.covered = Some((requested_at, verdict.clone()));
            return Ok(verdict);
        }
    }

    async fn wait_for_run(
        &self,
        before: &CompilerRuns,
        generation: u64,
        deadline: Instant,
    ) -> Result<RunEnd> {
        let start_deadline = deadline.min(Instant::now() + START_LIMIT);
        let mut activity = self.subscribe_activity();
        loop {
            activity.borrow_and_update();
            self.ensure_running()?;
            let progress = self.progress();
            if progress.generation() != generation {
                return Ok(RunEnd::Reloaded);
            }
            let runs = progress.compiler_runs();
            let begun = runs.have_begun_since(before);
            if begun && !runs.is_active() {
                return Ok(RunEnd::Ended);
            }
            let limit = if begun { deadline } else { start_deadline };
            let left = limit.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(if begun || runs.is_active() {
                    RunEnd::StillRunning
                } else {
                    RunEnd::NotStarted
                });
            }
            let _ = timeout(left, activity.changed()).await;
        }
    }

    /// Waits until no compiler run is active and none has begun for [`QUIET_PERIOD`].
    async fn wait_until_quiet(&self, deadline: Instant) -> Result<bool> {
        let mut activity = self.subscribe_activity();
        loop {
            activity.borrow_and_update();
            self.ensure_running()?;
            let progress = self.progress();
            let runs = progress.compiler_runs();
            let now = Instant::now();
            let quiet_at = runs.changed_at.map_or(now, |at| at + QUIET_PERIOD);
            if !runs.is_active() && now >= quiet_at {
                return Ok(true);
            }
            let limit = if runs.is_active() {
                deadline
            } else {
                deadline.min(quiet_at)
            };
            if now >= deadline {
                return Ok(false);
            }
            let left = limit.saturating_duration_since(now);
            let _ = timeout(left, activity.changed()).await;
        }
    }

    fn ensure_running(&self) -> Result<()> {
        if self.is_alive() {
            return Ok(());
        }
        Err(FastLspError::ServerExited(
            "process ended while the compiler was running".to_string(),
        ))
    }

    /// Explains why the server says that something is wrong with the project, if it does.
    pub(crate) fn health_verdict(&self) -> Option<Verdict> {
        let progress = self.progress();
        let (health, message) = progress.health()?;
        Some(
            if health == ServerHealth::Error || message.starts_with(START_FAILURE) {
                Verdict::unavailable(message)
            } else {
                Verdict::partial(message)
            },
        )
    }

    /// Returns a message of the latest run that did not become a diagnostic.
    async fn unlocated_message(&self) -> Result<Option<String>> {
        let deadline = Instant::now() + LOG_LIMIT;
        let mut activity = self.subscribe_activity();
        let messages = loop {
            activity.borrow_and_update();
            let Some((seen, running, messages)) =
                self.with_compiler_log(|log| (log.seen, log.running, log.messages.clone()))
            else {
                return Ok(None);
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if !running || left.is_zero() {
                // Other versions may log differently. Then there is nothing to compare.
                break if seen { messages } else { Vec::new() };
            }
            let _ = timeout(left, activity.changed()).await;
        };
        let store = self.lock_diagnostics()?;
        Ok(messages
            .into_iter()
            .find(|message| !store.has_pushed_message(message)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_workspace_has_to_begin_a_new_run() {
        let mut runs = CompilerRuns::default();
        let none = runs.clone();
        assert!(!runs.have_begun_since(&none));
        runs.on_progress("rustAnalyzer/Indexing", "begin");
        assert!(!runs.is_active() && !runs.have_begun_since(&none));

        runs.on_progress("rust-analyzer/flycheck/0", "begin");
        runs.on_progress("rust-analyzer/flycheck/1", "begin");
        assert!(runs.is_active() && runs.have_begun_since(&none));
        runs.on_progress("rust-analyzer/flycheck/0", "end");
        assert!(runs.is_active());
        runs.on_progress("rust-analyzer/flycheck/1", "end");
        assert!(!runs.is_active());

        let first = runs.clone();
        assert!(!runs.have_begun_since(&first));
        runs.on_progress("rust-analyzer/flycheck/0", "begin");
        assert!(!runs.have_begun_since(&first));
        runs.on_progress("rust-analyzer/flycheck/1", "begin");
        assert!(runs.have_begun_since(&first));
    }

    #[test]
    fn log_keeps_the_messages_of_the_latest_run() {
        let mut log = CompilerLog::default();
        log.on_line("DEBUG did restart flycheck origin=Cargo command=\"cargo\"");
        for message in [
            "old one",
            "`#[panic_handler]` function required, but not found",
        ] {
            log.on_line(&format!(
                "2026 TRACE diagnostic received flycheck_id=0 {message} package_id=\"x#0.1.0\""
            ));
        }
        assert!(log.seen && log.running);
        assert_eq!(log.messages.len(), 2);

        log.on_line("DEBUG did restart flycheck origin=Cargo command=\"cargo\"");
        for message in [
            "aborting due to 2 previous errors; 1 warning emitted",
            "1 warning emitted",
            "2 warnings emitted",
            "mismatched types",
            "first line of several",
        ] {
            log.on_line(&format!(
                "TRACE diagnostic received flycheck_id=12 {message}"
            ));
        }
        log.on_line("DEBUG flycheck finished flycheck_id=12");
        assert!(!log.running);
        assert_eq!(log.messages, ["mismatched types", "first line of several"]);
    }
}
