//! `fj pr checks N --watch`: wait for every check on a pull request's head
//! commit, then exit with a status that says how the wait ended.
//!
//! A check is a job of an Actions run for the head commit, or a commit status
//! posted by something other than this repository's Actions (external CI).
//! Only the newest run per workflow and event counts, so a run that was
//! cancelled because a newer push superseded it does not fail the wait.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde::Serialize;

use crate::api;
use crate::api::pull::CommitStatus;
use crate::api::workflow::{ShaRun, WorkflowRunJob};
use crate::client::{ApiError, Client};
use crate::output;

/// `--timeout` passed with checks still pending.
pub const EXIT_TIMEOUT: u8 = 6;
/// Nothing reported on the head commit within the grace period.
pub const EXIT_NO_CHECKS: u8 = 7;
const EXIT_FAILED: u8 = 1;

/// Pages of runs read per poll. A head commit has a handful of runs, and a
/// server that ignores the SHA filter must not cost a full history walk.
const RUN_PAGES: u32 = 4;
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// How a wait that did not succeed ended. `main` exits with `code`.
#[derive(Debug, thiserror::Error)]
#[error("{headline}")]
pub struct WaitEnded {
    pub code: u8,
    headline: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Failed,
    Timeout,
    NoChecks,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Passed,
    Failed,
    Pending,
}

/// Skipped jobs and `warning` statuses pass; anything not terminal is pending.
fn state_of(status: &str) -> State {
    match status {
        "success" | "skipped" | "warning" => State::Passed,
        "failure" | "cancelled" | "timed_out" | "error" => State::Failed,
        _ => State::Pending,
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Row {
    pub name: String,
    pub workflow: Option<String>,
    pub event: Option<String>,
    pub status: String,
    /// The run's API id and its per-repo number (what `fj run view` takes).
    /// Both are null for a commit status, which has no run here.
    pub run_id: Option<u64>,
    pub run_number: Option<u64>,
    pub job_id: Option<u64>,
    pub elapsed_seconds: Option<i64>,
    pub url: Option<String>,
    /// `actions` for a job of this repository's Actions, `status` for a
    /// commit status posted from elsewhere.
    pub source: &'static str,
    #[serde(skip)]
    task_id: Option<u64>,
}

impl Row {
    fn label(&self) -> String {
        match (&self.workflow, &self.event) {
            (Some(wf), Some(ev)) if !ev.is_empty() => {
                format!("{} / {} ({ev})", workflow_label(wf), self.name)
            }
            (Some(wf), _) => format!("{} / {}", workflow_label(wf), self.name),
            _ => self.name.clone(),
        }
    }
}

fn workflow_label(workflow_id: &str) -> &str {
    let file = workflow_id.rsplit('/').next().unwrap_or(workflow_id);
    file.strip_suffix(".yml")
        .or_else(|| file.strip_suffix(".yaml"))
        .unwrap_or(file)
}

/// The newest run per workflow and event. Older runs on the same head are
/// reruns or superseded runs and say nothing about the commit any more.
fn latest_runs(runs: Vec<ShaRun>) -> Vec<ShaRun> {
    let mut newest: HashMap<(String, String), ShaRun> = HashMap::new();
    for run in runs {
        let key = (run.workflow_id.clone(), run.event.clone());
        match newest.get(&key) {
            Some(kept) if kept.id >= run.id => {}
            _ => {
                newest.insert(key, run);
            }
        }
    }
    let mut out: Vec<ShaRun> = newest.into_values().collect();
    out.sort_by(|a, b| (&a.workflow_id, &a.event, a.id).cmp(&(&b.workflow_id, &b.event, b.id)));
    out
}

/// One row per job. Forgejo reruns a job in place (same id, higher
/// `attempt`), so the job id is the key: two jobs that share a name, such as
/// matrix legs, are two checks. A repeated id keeps its latest attempt. A run
/// with no jobs yet becomes one row of its own so a run that could not queue
/// (a workflow error) still fails the wait, and one still being set up keeps
/// it pending.
fn job_rows(run: &ShaRun, jobs: Vec<WorkflowRunJob>) -> Vec<Row> {
    let base = Row {
        name: String::new(),
        workflow: Some(run.workflow_id.clone()),
        event: Some(run.event.clone()),
        status: String::new(),
        run_id: Some(run.id).filter(|id| *id > 0),
        run_number: Some(run.run_number).filter(|n| *n > 0),
        job_id: None,
        elapsed_seconds: None,
        url: None,
        source: "actions",
        task_id: None,
    };
    let mut latest: Vec<WorkflowRunJob> = Vec::new();
    for job in jobs {
        match latest
            .iter_mut()
            .find(|kept| job.id > 0 && kept.id == job.id)
        {
            Some(kept) if kept.attempt < job.attempt => *kept = job,
            Some(_) => {}
            None => latest.push(job),
        }
    }
    if latest.is_empty() {
        return vec![Row {
            name: "(no jobs)".to_string(),
            status: run.outcome().to_string(),
            elapsed_seconds: run
                .created_at
                .filter(|_| state_of(run.outcome()) == State::Pending)
                .map(|t| seconds_between(t, Utc::now())),
            ..base
        }];
    }
    latest
        .into_iter()
        .enumerate()
        .map(|(i, job)| Row {
            name: job.display_name(i + 1),
            status: job.status.clone(),
            job_id: Some(job.id).filter(|id| *id > 0),
            task_id: job.task_id.filter(|id| *id > 0),
            ..base.clone()
        })
        .collect()
}

/// Commit statuses that are not this repository's own Actions. Those are
/// already rows as jobs, and counting them twice would let a stale status
/// outvote the job it mirrors. When Actions cannot be read, every status is
/// all there is.
fn status_rows(statuses: &[CommitStatus], owner: &str, name: &str, actions: bool) -> Vec<Row> {
    let own = format!("/{owner}/{name}/actions/").to_lowercase();
    statuses
        .iter()
        .filter(|s| !actions || !s.target_url.to_lowercase().contains(&own))
        .map(|s| Row {
            name: s.context.clone(),
            workflow: None,
            event: None,
            status: s.status.to_lowercase(),
            run_id: None,
            run_number: None,
            job_id: None,
            elapsed_seconds: None,
            url: Some(s.target_url.clone()).filter(|u| !u.is_empty()),
            source: "status",
            task_id: None,
        })
        .collect()
}

/// What a check is, for noticing that a new one appeared: its run, or the
/// context of a commit status. Jobs inside a known run do not count as new.
fn arrival_key(row: &Row) -> String {
    match (row.source, row.run_id) {
        ("actions", Some(id)) => format!("run:{id}"),
        ("actions", None) => format!(
            "run:{}:{}",
            row.workflow.as_deref().unwrap_or(""),
            row.event.as_deref().unwrap_or("")
        ),
        _ => format!("status:{}", row.name),
    }
}

/// Fail fast on any failed check; succeed only when there is at least one
/// check and every check passed. `None` means keep waiting.
fn judge(rows: &[Row]) -> Option<Outcome> {
    if rows.iter().any(|r| state_of(&r.status) == State::Failed) {
        return Some(Outcome::Failed);
    }
    if !rows.is_empty() && rows.iter().all(|r| state_of(&r.status) == State::Passed) {
        return Some(Outcome::Success);
    }
    None
}

fn counts(rows: &[Row]) -> (usize, usize, usize) {
    rows.iter()
        .fold((0, 0, 0), |(p, f, w), r| match state_of(&r.status) {
            State::Passed => (p + 1, f, w),
            State::Failed => (p, f + 1, w),
            State::Pending => (p, f, w + 1),
        })
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn seconds_between(start: DateTime<Utc>, end: DateTime<Utc>) -> i64 {
    (end - start).num_seconds().max(0)
}

pub fn format_elapsed(secs: i64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// Seconds in a wait flag: a bare number of seconds, or unit runs such as
/// `90s`, `10m`, `1h30m`.
pub fn parse_wait(input: &str) -> std::result::Result<u64, String> {
    let invalid = || format!("'{input}' is not a duration (use 30, 90s, 10m, or 1h30m)");
    let text = input.trim();
    if text.is_empty() {
        return Err(invalid());
    }
    if let Ok(n) = text.parse::<u64>() {
        return Ok(n);
    }
    let mut total: u64 = 0;
    let mut digits = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let scale = match c.to_ascii_lowercase() {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return Err(invalid()),
        };
        let n: u64 = digits.parse().map_err(|_| invalid())?;
        digits.clear();
        total = n
            .checked_mul(scale)
            .and_then(|s| total.checked_add(s))
            .ok_or_else(invalid)?;
    }
    if !digits.is_empty() {
        return Err(invalid());
    }
    Ok(total)
}

#[derive(Debug, Clone)]
pub struct WaitConfig {
    pub interval: Duration,
    pub timeout: Duration,
    pub grace: Duration,
    /// Print a line to stderr whenever the counts change.
    pub progress: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub outcome: Outcome,
    pub pr: u64,
    /// The head commit the outcome is about; null only if it was never read.
    pub head_sha: Option<String>,
    pub elapsed_seconds: i64,
    /// How often the head moved during the wait, each restarting it.
    pub restarts: u32,
    pub passed: usize,
    pub failed: usize,
    pub pending: usize,
    pub checks: Vec<Row>,
    pub notes: Vec<String>,
}

impl Report {
    fn headline(&self) -> String {
        let on = self
            .head_sha
            .as_deref()
            .map(|s| format!(" on {}", short(s)))
            .unwrap_or_default();
        let after = format_elapsed(self.elapsed_seconds);
        match self.outcome {
            Outcome::Success => {
                format!("{} passed{on}", plural(self.checks.len(), "check"))
            }
            Outcome::Failed => format!("{} failed{on}", plural(self.failed, "check")),
            Outcome::Timeout => format!(
                "timed out after {after} with {} pending{on}",
                plural(self.pending, "check")
            ),
            Outcome::NoChecks => format!("no checks reported{on} after {after}"),
            Outcome::Error => format!("the wait stopped on an error{on}"),
        }
    }

    pub fn exit(&self) -> Result<()> {
        let code = match self.outcome {
            Outcome::Success => return Ok(()),
            Outcome::Failed | Outcome::Error => EXIT_FAILED,
            Outcome::Timeout => EXIT_TIMEOUT,
            Outcome::NoChecks => EXIT_NO_CHECKS,
        };
        Err(WaitEnded {
            code,
            headline: self.headline(),
        }
        .into())
    }

    pub fn text(&self) -> String {
        let mut out = format!("{}\n", output::bold(&self.headline()));
        if !self.checks.is_empty() {
            let rows: Vec<Vec<String>> = self
                .checks
                .iter()
                .map(|r| {
                    vec![
                        output::action_status(if r.status.is_empty() {
                            "unknown"
                        } else {
                            &r.status
                        }),
                        r.label(),
                        r.run_number
                            .map(|n| format!("#{n}"))
                            .unwrap_or_else(|| "(none)".into()),
                        r.elapsed_seconds
                            .map(format_elapsed)
                            .unwrap_or_else(|| "-".into()),
                    ]
                })
                .collect();
            out.push_str(&output::render_table(
                &["STATUS", "CHECK", "RUN", "ELAPSED"],
                &rows,
            ));
        }
        for note in &self.notes {
            out.push_str(&format!("note: {note}\n"));
        }
        out
    }
}

struct Snapshot {
    sha: String,
    rows: Vec<Row>,
    actions_unavailable: bool,
    awaiting_approval: bool,
    /// Not every run for the head was read (page cap, or a server that
    /// ignores the commit filter), so an unread run could still fail.
    incomplete: bool,
}

/// A later page of the run list could not be read. Its status alone (404 or
/// 403) would end the wait, but the first page already answered, so the
/// route exists and the next poll gets another try.
#[derive(Debug)]
struct RunPageLost;

impl std::fmt::Display for RunPageLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a later page of the run list could not be read")
    }
}

/// Jobs of runs already finished, which cannot change any more.
type Settled = HashMap<u64, Vec<Row>>;

async fn poll(
    client: &Client,
    owner: &str,
    name: &str,
    number: u64,
    settled: &mut Settled,
) -> Result<Snapshot> {
    let pr = api::pull::get(client, owner, name, number).await?;
    let sha = pr.head.sha;
    // Page 1 answering 404 or 403 is reported as `unavailable`, so a 404 or
    // 403 here came from a later page.
    let runs = api::workflow::runs_for_sha(client, owner, name, &sha, RUN_PAGES)
        .await
        .map_err(|err| match api_status(&err) {
            Some(StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) => err.context(RunPageLost),
            _ => err,
        })?;
    let mut rows = Vec::new();
    let mut awaiting_approval = false;
    for run in latest_runs(runs.runs) {
        let finished = state_of(run.outcome()) != State::Pending;
        // A finished run's jobs cannot change, but a rerun puts the same run
        // back to pending, so the cache is only trusted for a finished run.
        if finished {
            if let Some(cached) = settled.get(&run.id) {
                rows.extend(cached.iter().cloned());
                continue;
            }
        } else {
            settled.remove(&run.id);
        }
        awaiting_approval |= run.need_approval && !finished;
        let jobs = match api::workflow::jobs_for_run(client, owner, name, run.id).await {
            Ok(jobs) => jobs,
            // Servers without the jobs route still report the run itself.
            Err(err) if api_status(&err) == Some(StatusCode::NOT_FOUND) => Vec::new(),
            Err(err) => return Err(err),
        };
        let these = job_rows(&run, jobs);
        if finished && these.iter().all(|r| state_of(&r.status) != State::Pending) {
            settled.insert(run.id, these.clone());
        }
        rows.extend(these);
    }
    let scan = api::pull::combined_status_all(client, owner, name, &sha).await?;
    rows.extend(status_rows(
        &scan.combined.statuses,
        owner,
        name,
        !runs.unavailable,
    ));
    Ok(Snapshot {
        sha,
        rows,
        actions_unavailable: runs.unavailable,
        awaiting_approval,
        incomplete: !runs.complete,
    })
}

fn api_status(err: &anyhow::Error) -> Option<StatusCode> {
    err.chain()
        .find_map(|c| c.downcast_ref::<ApiError>())
        .map(|e| e.status)
}

/// Only a missing PR or repository, a refused token and JSON that does not fit
/// the expected shape end the wait early. Server errors, rate limits, network
/// trouble, a body that is markup rather than JSON (often a proxy's error
/// page) and a lost later page of runs are retried until the timeout, since a
/// CI wait is exactly when a server is busiest. A JSON body that fails to
/// decode is a schema mismatch, which no retry will fix.
fn is_fatal(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<RunPageLost>().is_some()
        || err.downcast_ref::<crate::client::NonJsonBody>().is_some()
    {
        return false;
    }
    match api_status(err) {
        Some(StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS) => false,
        Some(status) => status.is_client_error(),
        None => !err.chain().any(|c| {
            c.downcast_ref::<reqwest::Error>()
                .is_some_and(|e| !e.is_builder() && !e.is_decode())
        }),
    }
}

fn backoff(interval: Duration, failures: u32) -> Duration {
    let factor = 1u32 << failures.min(6);
    interval
        .saturating_mul(factor)
        .min(MAX_BACKOFF.max(interval))
}

/// Per-job elapsed time from the runner tasks, read once when the wait ends.
/// Best effort: a job whose task cannot be read keeps a missing time.
async fn fill_elapsed(client: &Client, owner: &str, name: &str, rows: &mut [Row]) {
    let mut by_run: HashMap<u64, Vec<u64>> = HashMap::new();
    for row in rows.iter() {
        if let (Some(run), Some(task)) = (row.run_number, row.task_id) {
            by_run.entry(run).or_default().push(task);
        }
    }
    let now = Utc::now();
    for (run, wanted) in by_run {
        let Ok(list) = api::workflow::list_run_tasks(client, owner, name, run, &wanted).await
        else {
            continue;
        };
        for task in list.tasks {
            let Ok(id) = task.id.parse::<u64>() else {
                continue;
            };
            let Some(row) = rows
                .iter_mut()
                .find(|r| r.run_number == Some(run) && r.task_id == Some(id))
            else {
                continue;
            };
            let Some(start) = task.started_at.or(task.created_at) else {
                continue;
            };
            let end = if state_of(&row.status) == State::Pending {
                now
            } else {
                task.stopped_at.or(task.updated_at).unwrap_or(now)
            };
            row.elapsed_seconds = Some(seconds_between(start, end));
        }
    }
}

struct Context<'a> {
    outcome: Outcome,
    sha: &'a str,
    rows: &'a [Row],
    restarts: u32,
    has_workflows: Option<bool>,
    actions_unavailable: bool,
    awaiting_approval: bool,
    incomplete: bool,
    last_error: Option<&'a str>,
}

/// The plain-words explanations printed under the table.
fn notes(cx: &Context<'_>) -> Vec<String> {
    let mut out = Vec::new();
    let at = short(cx.sha);
    if cx.restarts > 0 {
        out.push(format!(
            "the pull request's head moved during the wait ({}), so the wait restarted; the result is for {}",
            plural(cx.restarts as usize, "time"),
            cx.sha
        ));
    }
    if cx.actions_unavailable {
        out.push(
            "Actions runs could not be read for this repository (not enabled, or not visible to this token); only commit statuses were read".into(),
        );
    }
    if cx.incomplete {
        out.push(format!(
            "not every run for {at} could be read (more than {RUN_PAGES} pages, or the server ignored the commit filter); a run that was not read could still fail, so the wait does not report success"
        ));
    }
    if cx.rows.is_empty() && matches!(cx.outcome, Outcome::NoChecks | Outcome::Timeout) {
        out.push(match cx.has_workflows {
            Some(true) => format!(
                "this repository has workflow files at {at}, but none of them started a run for it; their branch or path filters may exclude this change"
            ),
            Some(false) => format!(
                "there are no workflow files at {at} and no commit statuses, so nothing will report on it"
            ),
            None => format!("nothing reported on {at} within the wait"),
        });
    }
    if cx.outcome == Outcome::Timeout {
        let waiting = cx.rows.iter().filter(|r| r.status == "waiting").count();
        if waiting > 0 {
            out.push(format!(
                "{} never left `waiting`; no online runner may match the labels in their `runs-on`",
                plural(waiting, "job")
            ));
        }
    }
    if cx.awaiting_approval {
        out.push("a run is waiting for a maintainer to approve it before it can start".into());
    }
    let skipped = cx.rows.iter().filter(|r| r.status == "skipped").count();
    if skipped > 0 {
        out.push(format!(
            "{} counted as passing",
            plural(skipped, "skipped job")
        ));
    }
    if let Some(err) = cx.last_error {
        out.push(format!(
            "the last poll failed and was going to be retried: {err}"
        ));
    }
    out
}

/// Poll until every check on the head passes, one fails, the grace period
/// passes with nothing reported, or the timeout passes. A fatal API error is
/// returned beside the report so `--json` can still say what happened.
pub async fn wait(
    client: &Client,
    owner: &str,
    name: &str,
    number: u64,
    cfg: &WaitConfig,
) -> (Report, Option<anyhow::Error>) {
    let started = Instant::now();
    let deadline = started + cfg.timeout;
    let interval = cfg.interval.max(Duration::from_millis(1));
    let mut head_since = started;
    let mut settled = Settled::new();
    let mut last: Option<Snapshot> = None;
    let mut restarts: u32 = 0;
    let mut failures: u32 = 0;
    let mut last_error: Option<String> = None;
    let mut last_line = String::new();
    // Runs and statuses seen on the current head, and when the last new one
    // appeared. Forgejo creates a pull_request run only after its test merge,
    // so a push run can be green before the others exist.
    let mut seen: HashSet<String> = HashSet::new();
    let mut last_arrival = started;
    let mut said_quiet = false;

    let (outcome, fatal) = loop {
        match poll(client, owner, name, number, &mut settled).await {
            Ok(snap) => {
                failures = 0;
                last_error = None;
                if let Some(prev) = last.as_ref().filter(|p| p.sha != snap.sha) {
                    restarts += 1;
                    head_since = Instant::now();
                    last_arrival = head_since;
                    seen.clear();
                    said_quiet = false;
                    settled.clear();
                    if cfg.progress {
                        eprintln!(
                            "head moved from {} to {}; restarting the wait",
                            short(&prev.sha),
                            short(&snap.sha)
                        );
                    }
                }
                if cfg.progress {
                    let (p, f, w) = counts(&snap.rows);
                    let line = if snap.rows.is_empty() {
                        format!("{}: no checks yet", short(&snap.sha))
                    } else {
                        format!("{}: {p} passed, {f} failed, {w} pending", short(&snap.sha))
                    };
                    if line != last_line {
                        eprintln!("{line}");
                        last_line = line;
                    }
                }
                for key in snap.rows.iter().map(arrival_key) {
                    if seen.insert(key) {
                        last_arrival = Instant::now();
                    }
                }
                // Success needs the head to have been watched for --grace and
                // no new run or status for another --grace, so a run that
                // has not been created yet cannot be missed.
                let quiet =
                    head_since.elapsed() >= cfg.grace && last_arrival.elapsed() >= cfg.grace;
                let verdict = match judge(&snap.rows) {
                    Some(Outcome::Success) if snap.incomplete => None,
                    Some(Outcome::Success) if !quiet => {
                        if cfg.progress && !said_quiet {
                            eprintln!(
                                "{}: every check passed; waiting {} for late runs",
                                short(&snap.sha),
                                format_elapsed(cfg.grace.as_secs() as i64)
                            );
                            said_quiet = true;
                        }
                        None
                    }
                    verdict => verdict,
                };
                let empty_past_grace =
                    snap.rows.is_empty() && !snap.incomplete && head_since.elapsed() >= cfg.grace;
                last = Some(snap);
                if let Some(outcome) = verdict {
                    break (outcome, None);
                }
                if empty_past_grace {
                    break (Outcome::NoChecks, None);
                }
            }
            Err(err) if is_fatal(&err) => break (Outcome::Error, Some(err)),
            Err(err) => {
                failures += 1;
                if cfg.progress {
                    eprintln!("poll failed, retrying: {err:#}");
                }
                last_error = Some(format!("{err:#}"));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            break (Outcome::Timeout, None);
        }
        tokio::time::sleep(backoff(interval, failures).min(deadline - now)).await;
    };

    let (sha, mut rows, actions_unavailable, awaiting_approval, incomplete) = match last {
        Some(s) => (
            Some(s.sha),
            s.rows,
            s.actions_unavailable,
            s.awaiting_approval,
            s.incomplete,
        ),
        None => (None, Vec::new(), false, false, false),
    };
    fill_elapsed(client, owner, name, &mut rows).await;
    let has_workflows = match (&sha, rows.is_empty() && !actions_unavailable) {
        (Some(sha), true) => api::workflow::has_workflows_at(client, owner, name, sha).await,
        _ => None,
    };
    let mut note_list = notes(&Context {
        outcome,
        sha: sha.as_deref().unwrap_or(""),
        rows: &rows,
        restarts,
        has_workflows,
        actions_unavailable,
        awaiting_approval,
        incomplete,
        last_error: last_error.as_deref(),
    });
    if let Some(err) = &fatal {
        note_list.push(format!("{err:#}"));
    }
    let (passed, failed, pending) = counts(&rows);
    let report = Report {
        outcome,
        pr: number,
        head_sha: sha,
        elapsed_seconds: started.elapsed().as_secs() as i64,
        restarts,
        passed,
        failed,
        pending,
        checks: rows,
        notes: note_list,
    };
    (report, fatal)
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub async fn run(args: crate::cli::pr::ChecksArgs, host: Option<&str>) -> Result<()> {
    let ctx = crate::cli::context::resolve_repo(args.r.repo.as_deref(), host)?;
    let cfg = WaitConfig {
        interval: Duration::from_secs(args.interval.max(1)),
        timeout: Duration::from_secs(args.timeout),
        grace: Duration::from_secs(args.grace),
        progress: !args.json,
    };
    let (report, fatal) = wait(&ctx.client, &ctx.owner, &ctx.name, args.number, &cfg).await;
    // The summary goes out on every exit path, errors included; the error
    // itself follows on stderr.
    if args.json {
        output::print_json(&serde_json::to_value(&report)?)?;
    } else {
        print!("{}", report.text());
    }
    if let Some(err) = fatal {
        return Err(err);
    }
    report.exit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn run(id: u64, number: u64, wf: &str, status: &str) -> ShaRun {
        ShaRun {
            id,
            run_number: number,
            head_sha: "abc".into(),
            workflow_id: wf.into(),
            event: "pull_request".into(),
            status: status.into(),
            ..ShaRun::default()
        }
    }

    fn job(id: u64, attempt: u32, name: &str, status: &str) -> WorkflowRunJob {
        serde_json::from_value(serde_json::json!({
            "id": id, "attempt": attempt, "name": name, "status": status
        }))
        .unwrap()
    }

    fn row(status: &str) -> Row {
        Row {
            name: "x".into(),
            workflow: None,
            event: None,
            status: status.into(),
            run_id: None,
            run_number: None,
            job_id: None,
            elapsed_seconds: None,
            url: None,
            source: "status",
            task_id: None,
        }
    }

    #[test]
    fn judge_fails_fast_succeeds_only_when_all_pass_and_waits_otherwise() {
        assert_eq!(judge(&[]), None);
        assert_eq!(
            judge(&[row("running"), row("failure")]),
            Some(Outcome::Failed)
        );
        assert_eq!(judge(&[row("cancelled")]), Some(Outcome::Failed));
        assert_eq!(
            judge(&[row("success"), row("skipped")]),
            Some(Outcome::Success)
        );
        assert_eq!(judge(&[row("success"), row("waiting")]), None);
        assert_eq!(judge(&[row("blocked")]), None);
    }

    #[test]
    fn a_superseded_run_does_not_count() {
        let kept = latest_runs(vec![
            run(10, 1, "ci.yml", "cancelled"),
            run(12, 3, "ci.yml", "running"),
            run(11, 2, "lint.yml", "success"),
        ]);
        let ids: Vec<u64> = kept.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![12, 11]);
    }

    #[test]
    fn jobs_sharing_a_name_are_separate_checks() {
        // Matrix legs: one row per job id, as Forgejo returns them.
        let rows = job_rows(
            &run(5, 7, "ci.yml", "running"),
            vec![job(1, 2, "build", "failure"), job(2, 1, "build", "success")],
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(judge(&rows), Some(Outcome::Failed));
        assert_eq!(rows[0].job_id, Some(1));
        assert_eq!(rows[0].run_number, Some(7));
        assert_eq!(rows[0].label(), "ci / build (pull_request)");
    }

    #[test]
    fn a_job_rerun_in_place_reports_its_latest_attempt() {
        let rows = job_rows(
            &run(5, 7, "ci.yml", "running"),
            vec![job(1, 2, "build", "running"), job(1, 1, "build", "failure")],
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "running");
    }

    #[test]
    fn a_run_without_jobs_is_a_row_so_a_queue_failure_fails() {
        let rows = job_rows(&run(5, 7, "ci.yml", "failure"), Vec::new());
        assert_eq!(rows.len(), 1);
        assert_eq!(judge(&rows), Some(Outcome::Failed));
    }

    #[test]
    fn statuses_from_own_actions_are_not_counted_twice() {
        let st = |ctx: &str, url: &str| CommitStatus {
            status: "pending".into(),
            context: ctx.into(),
            target_url: url.into(),
            ..serde_json::from_value(serde_json::json!({})).unwrap()
        };
        let statuses = vec![
            st(
                "ci / build",
                "https://forge.example/o/r/actions/runs/3/jobs/0",
            ),
            st("external", "https://ci.example/build/9"),
        ];
        let rows = status_rows(&statuses, "o", "r", true);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "external");
        assert_eq!(rows[0].run_number, None);
        assert_eq!(status_rows(&statuses, "o", "r", false).len(), 2);
    }

    #[test]
    fn wait_flags_take_seconds_or_units() {
        assert_eq!(parse_wait("30"), Ok(30));
        assert_eq!(parse_wait("90s"), Ok(90));
        assert_eq!(parse_wait("10m"), Ok(600));
        assert_eq!(parse_wait("1h30m"), Ok(5400));
        assert!(parse_wait("").is_err());
        assert!(parse_wait("10x").is_err());
        assert!(parse_wait("m").is_err());
        assert!(parse_wait("5m3").is_err());
    }

    #[test]
    fn elapsed_reads_at_a_glance() {
        assert_eq!(format_elapsed(42), "42s");
        assert_eq!(format_elapsed(192), "3m12s");
        assert_eq!(format_elapsed(3720), "1h02m");
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        let one = Duration::from_secs(1);
        assert_eq!(backoff(one, 0), one);
        assert_eq!(backoff(one, 2), Duration::from_secs(4));
        assert_eq!(backoff(one, 20), MAX_BACKOFF);
        assert_eq!(backoff(Duration::from_secs(90), 3), Duration::from_secs(90));
    }

    #[test]
    fn only_client_errors_are_fatal() {
        let api = |code: u16| -> anyhow::Error {
            ApiError {
                status: StatusCode::from_u16(code).unwrap(),
                url: String::new(),
                message: String::new(),
                body: String::new(),
            }
            .into()
        };
        assert!(is_fatal(&api(404)));
        assert!(is_fatal(&api(401)));
        assert!(is_fatal(&api(403)));
        assert!(!is_fatal(&api(502)));
        assert!(!is_fatal(&api(429)));
        assert!(!is_fatal(&api(404).context(RunPageLost)));
        let markup = serde_json::from_str::<u8>("<html>").unwrap_err();
        assert!(!is_fatal(
            &anyhow::Error::new(markup)
                .context(crate::client::NonJsonBody)
                .context("decoding JSON response")
        ));
        let schema = serde_json::from_str::<u8>("{}").unwrap_err();
        assert!(is_fatal(
            &anyhow::Error::new(schema).context("decoding JSON response")
        ));
        assert!(is_fatal(&anyhow::anyhow!("no repository")));
    }

    #[test]
    fn notes_explain_an_empty_head_in_plain_words() {
        let cx = |has| Context {
            outcome: Outcome::NoChecks,
            sha: "abcdef0123",
            rows: &[],
            restarts: 0,
            has_workflows: has,
            actions_unavailable: false,
            awaiting_approval: false,
            incomplete: false,
            last_error: None,
        };
        assert!(notes(&cx(Some(true)))[0].contains("filters may exclude"));
        assert!(notes(&cx(Some(false)))[0].contains("no workflow files at abcdef0"));
    }

    #[test]
    fn notes_name_jobs_stuck_waiting_and_skipped_jobs() {
        let rows = vec![row("waiting"), row("skipped")];
        let n = notes(&Context {
            outcome: Outcome::Timeout,
            sha: "abc",
            rows: &rows,
            restarts: 1,
            has_workflows: None,
            actions_unavailable: false,
            awaiting_approval: false,
            incomplete: false,
            last_error: None,
        });
        assert!(n
            .iter()
            .any(|l| l.contains("restarted; the result is for abc")));
        assert!(n.iter().any(|l| l.contains("1 job never left `waiting`")));
        assert!(n
            .iter()
            .any(|l| l.contains("1 skipped job counted as passing")));
    }

    #[test]
    fn report_exit_codes_are_distinct() {
        let report = |outcome| Report {
            outcome,
            pr: 1,
            head_sha: Some("abc".into()),
            elapsed_seconds: 0,
            restarts: 0,
            passed: 0,
            failed: 0,
            pending: 0,
            checks: Vec::new(),
            notes: Vec::new(),
        };
        let code = |o| {
            report(o)
                .exit()
                .err()
                .and_then(|e| e.downcast::<WaitEnded>().ok())
                .map(|w| w.code)
        };
        assert_eq!(code(Outcome::Success), None);
        assert_eq!(code(Outcome::Failed), Some(1));
        assert_eq!(code(Outcome::Timeout), Some(EXIT_TIMEOUT));
        assert_eq!(code(Outcome::NoChecks), Some(EXIT_NO_CHECKS));
    }

    #[test]
    fn an_error_report_still_prints_its_table_and_notes() {
        let mut check = row("running");
        check.run_number = Some(7);
        let report = Report {
            outcome: Outcome::Error,
            pr: 1,
            head_sha: Some("abcdef0123".into()),
            elapsed_seconds: 5,
            restarts: 0,
            passed: 0,
            failed: 0,
            pending: 1,
            checks: vec![check],
            notes: vec!["token refused".into()],
        };
        let text = report.text();
        assert!(text.contains("stopped on an error on abcdef0"));
        assert!(text.contains("#7"));
        assert!(text.contains("note: token refused"));
    }

    // End-to-end waits against a mock server. Times are milliseconds so the
    // suite stays fast; the loop treats them exactly like seconds.

    const SHA: &str = "abc1234def";

    fn cfg(timeout_ms: u64, grace_ms: u64) -> WaitConfig {
        WaitConfig {
            interval: Duration::from_millis(20),
            timeout: Duration::from_millis(timeout_ms),
            grace: Duration::from_millis(grace_ms),
            progress: false,
        }
    }

    async fn server_with_pr(sha: &str) -> MockServer {
        let server = MockServer::start().await;
        mount_pr(&server, sha).await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/repos/o/r/commits/{SHA}/status")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "state": "", "sha": SHA, "statuses": [], "total_count": 0
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/tasks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "workflow_runs": [], "total_count": 0
            })))
            .mount(&server)
            .await;
        server
    }

    fn pr_json(sha: &str) -> serde_json::Value {
        serde_json::json!({
            "id": 1, "number": 9, "title": "t", "state": "open",
            "user": {"id": 1, "login": "alice"},
            "html_url": "https://forge.example/o/r/pulls/9",
            "head": {"ref": "topic", "sha": sha},
            "base": {"ref": "main", "sha": "base"},
            "created_at": "2026-11-01T00:00:00Z",
            "updated_at": "2026-11-01T00:00:00Z"
        })
    }

    async fn mount_pr(server: &MockServer, sha: &str) {
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/9"))
            .respond_with(ResponseTemplate::new(200).set_body_json(pr_json(sha)))
            .mount(server)
            .await;
    }

    fn runs_body(runs: serde_json::Value) -> ResponseTemplate {
        let n = runs.as_array().map_or(0, Vec::len);
        ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"workflow_runs": runs, "total_count": n}))
    }

    fn sha_run(id: u64, wf: &str, status: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "index_in_repo": id + 100, "commit_sha": SHA,
            "workflow_id": wf, "event": "pull_request", "trigger_event": "pull_request", "status": status
        })
    }

    async fn mount_jobs(server: &MockServer, run_id: u64, jobs: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(format!(
                "/api/v1/repos/o/r/actions/runs/{run_id}/jobs"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(jobs))
            .mount(server)
            .await;
    }

    fn client(server: &MockServer) -> Client {
        let base = url::Url::parse(&format!("{}/api/v1/", server.uri())).unwrap();
        Client::for_base_url(base, "t".into()).unwrap()
    }

    #[tokio::test]
    async fn waits_through_a_delayed_enqueue_then_passes_every_job() {
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .and(query_param("head_sha", SHA))
            .respond_with(runs_body(serde_json::json!([])))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(runs_body(serde_json::json!([
                sha_run(1, "ci.yml", "success"),
                sha_run(2, "lint.yml", "success")
            ])))
            .mount(&server)
            .await;
        mount_jobs(
            &server,
            1,
            serde_json::json!([
                {"id": 10, "attempt": 1, "name": "build", "status": "success"},
                {"id": 11, "attempt": 1, "name": "docs", "status": "skipped"}
            ]),
        )
        .await;
        mount_jobs(
            &server,
            2,
            serde_json::json!([
                {"id": 20, "attempt": 1, "name": "clippy", "status": "success"}
            ]),
        )
        .await;

        let (report, fatal) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 300)).await;
        assert!(fatal.is_none(), "{fatal:?}");
        assert_eq!(report.outcome, Outcome::Success);
        assert_eq!(report.checks.len(), 3);

        assert_eq!(report.head_sha.as_deref(), Some(SHA));
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("skipped job counted as passing")));
        assert!(report.checks.iter().all(|r| r.run_number.is_some()));
    }

    #[tokio::test]
    async fn fails_fast_on_one_failed_job_while_others_still_run() {
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(runs_body(serde_json::json!([sha_run(
                1, "ci.yml", "running"
            )])))
            .mount(&server)
            .await;
        mount_jobs(
            &server,
            1,
            serde_json::json!([
                {"id": 10, "attempt": 1, "name": "build", "status": "running"},
                {"id": 11, "attempt": 1, "name": "test", "status": "failure"}
            ]),
        )
        .await;
        let (report, _) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 1_000)).await;
        assert_eq!(report.outcome, Outcome::Failed);
        assert_eq!((report.failed, report.pending), (1, 1));
        let code = report
            .exit()
            .unwrap_err()
            .downcast::<WaitEnded>()
            .unwrap()
            .code;
        assert_eq!(code, 1);
    }

    #[tokio::test]
    async fn a_cancelled_job_fails_the_wait() {
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(runs_body(serde_json::json!([sha_run(
                1,
                "ci.yml",
                "cancelled"
            )])))
            .mount(&server)
            .await;
        mount_jobs(
            &server,
            1,
            serde_json::json!([
                {"id": 10, "attempt": 1, "name": "build", "status": "cancelled"}
            ]),
        )
        .await;
        let (report, _) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 1_000)).await;
        assert_eq!(report.outcome, Outcome::Failed);
    }

    #[tokio::test]
    async fn jobs_that_never_leave_waiting_time_out_with_a_runner_note() {
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(runs_body(serde_json::json!([sha_run(
                1, "ci.yml", "waiting"
            )])))
            .mount(&server)
            .await;
        mount_jobs(
            &server,
            1,
            serde_json::json!([
                {"id": 10, "attempt": 1, "name": "build", "status": "waiting"}
            ]),
        )
        .await;
        let (report, _) = wait(&client(&server), "o", "r", 9, &cfg(150, 50)).await;
        assert_eq!(report.outcome, Outcome::Timeout);
        assert_eq!(report.pending, 1);
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("never left `waiting`")));
        let code = report
            .exit()
            .unwrap_err()
            .downcast::<WaitEnded>()
            .unwrap()
            .code;
        assert_eq!(code, EXIT_TIMEOUT);
    }

    #[tokio::test]
    async fn nothing_enqueued_within_grace_is_no_checks_and_says_why() {
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(runs_body(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/contents/.forgejo/workflows"))
            .and(query_param("ref", SHA))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"name": "ci.yml", "path": ".forgejo/workflows/ci.yml", "type": "file"}
            ])))
            .mount(&server)
            .await;
        let (report, _) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 60)).await;
        assert_eq!(report.outcome, Outcome::NoChecks);
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("filters may exclude")));
        let code = report
            .exit()
            .unwrap_err()
            .downcast::<WaitEnded>()
            .unwrap()
            .code;
        assert_eq!(code, EXIT_NO_CHECKS);
    }

    #[tokio::test]
    async fn a_moved_head_restarts_and_judges_the_new_commit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/9"))
            .respond_with(ResponseTemplate::new(200).set_body_json(pr_json("0ld0000")))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_pr(&server, SHA).await;
        for sha in ["0ld0000", SHA] {
            Mock::given(method("GET"))
                .and(path(format!("/api/v1/repos/o/r/commits/{sha}/status")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "state": "", "sha": sha, "statuses": [], "total_count": 0
                })))
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .and(query_param("head_sha", "0ld0000"))
            .respond_with(runs_body(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .and(query_param("head_sha", SHA))
            .respond_with(runs_body(serde_json::json!([sha_run(
                1, "ci.yml", "success"
            )])))
            .mount(&server)
            .await;
        mount_jobs(
            &server,
            1,
            serde_json::json!([
                {"id": 10, "attempt": 1, "name": "build", "status": "success"}
            ]),
        )
        .await;
        let (report, _) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 300)).await;
        assert_eq!(report.outcome, Outcome::Success);
        assert_eq!(report.restarts, 1);
        assert_eq!(report.head_sha.as_deref(), Some(SHA));
        assert!(report.notes.iter().any(|n| n.contains(SHA)));
    }

    #[tokio::test]
    async fn a_server_error_mid_wait_is_retried_not_fatal() {
        let server = server_with_pr(SHA).await;
        // Enough 503s to outlast the client's own retries once.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(3)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(runs_body(serde_json::json!([sha_run(
                1, "ci.yml", "success"
            )])))
            .mount(&server)
            .await;
        mount_jobs(
            &server,
            1,
            serde_json::json!([
                {"id": 10, "attempt": 1, "name": "build", "status": "success"}
            ]),
        )
        .await;
        let (report, fatal) = wait(&client(&server), "o", "r", 9, &cfg(20_000, 300)).await;
        assert!(fatal.is_none(), "{fatal:?}");
        assert_eq!(report.outcome, Outcome::Success);
    }

    async fn mount_runs_once(server: &MockServer, runs: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(runs_body(runs))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(server)
            .await;
    }

    async fn mount_runs(server: &MockServer, runs: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(runs_body(runs))
            .mount(server)
            .await;
    }

    fn one_job(id: u64, status: &str) -> serde_json::Value {
        serde_json::json!([{"id": id, "attempt": 1, "name": "build", "status": status}])
    }

    #[tokio::test]
    async fn a_green_run_does_not_pass_before_a_late_run_appears_and_fails() {
        // The push run is green at once; the pull_request run is created
        // after the test merge, one poll later, and fails.
        let server = server_with_pr(SHA).await;
        mount_runs_once(&server, serde_json::json!([sha_run(1, "a.yml", "success")])).await;
        mount_runs(
            &server,
            serde_json::json!([
                sha_run(1, "a.yml", "success"),
                sha_run(2, "b.yml", "failure")
            ]),
        )
        .await;
        mount_jobs(&server, 1, one_job(10, "success")).await;
        mount_jobs(&server, 2, one_job(20, "failure")).await;
        let (report, _) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 300)).await;
        assert_eq!(report.outcome, Outcome::Failed);
        assert_eq!((report.passed, report.failed), (1, 1));
    }

    #[tokio::test]
    async fn an_incomplete_run_list_never_passes_and_says_why() {
        // The server ignores `page`: every page repeats, so the reader stops
        // without reaching total_count.
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "workflow_runs": [sha_run(1, "a.yml", "success")], "total_count": 500
            })))
            .mount(&server)
            .await;
        mount_jobs(&server, 1, one_job(10, "success")).await;
        let (report, _) = wait(&client(&server), "o", "r", 9, &cfg(300, 50)).await;
        assert_eq!(report.outcome, Outcome::Timeout);
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("not every run for abc1234 could be read")));
    }

    #[tokio::test]
    async fn a_run_rerun_mid_wait_is_read_again_not_served_from_cache() {
        let server = server_with_pr(SHA).await;
        mount_runs_once(&server, serde_json::json!([sha_run(1, "a.yml", "success")])).await;
        mount_runs(&server, serde_json::json!([sha_run(1, "a.yml", "running")])).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs/1/jobs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(one_job(10, "success")))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_jobs(&server, 1, one_job(10, "failure")).await;
        let (report, _) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 300)).await;
        assert_eq!(report.outcome, Outcome::Failed);
    }

    #[tokio::test]
    async fn a_lost_later_page_of_runs_is_retried() {
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "workflow_runs": [sha_run(1, "a.yml", "success")], "total_count": 60
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(404))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .and(query_param("page", "2"))
            .respond_with(runs_body(serde_json::json!([])))
            .mount(&server)
            .await;
        mount_jobs(&server, 1, one_job(10, "success")).await;
        let (report, fatal) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 200)).await;
        assert!(fatal.is_none(), "{fatal:?}");
        assert_eq!(report.outcome, Outcome::Success);
    }

    #[tokio::test]
    async fn a_response_that_does_not_decode_is_retried() {
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>proxy</html>"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("Bad gateway", "text/html; charset=utf-8"),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_runs(&server, serde_json::json!([sha_run(1, "a.yml", "success")])).await;
        mount_jobs(&server, 1, one_job(10, "success")).await;
        let (report, fatal) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 200)).await;
        assert!(fatal.is_none(), "{fatal:?}");
        assert_eq!(report.outcome, Outcome::Success);
        let runs_reads = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().ends_with("/actions/runs"))
            .count();
        assert!(runs_reads >= 3, "both markup bodies were retried");
    }

    #[tokio::test]
    async fn json_that_does_not_fit_the_schema_fails_fast() {
        let server = server_with_pr(SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"workflow_runs": "not a list"})),
            )
            .mount(&server)
            .await;
        let (report, fatal) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 200)).await;
        let err = fatal.expect("a schema mismatch ends the wait");
        assert_eq!(report.outcome, Outcome::Error);
        assert!(err.chain().any(|c| c.is::<serde_json::Error>()), "{err:?}");
        assert_eq!(crate::error_exit_code(&err), 1);
        assert_eq!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path().ends_with("/actions/runs"))
                .count(),
            1,
            "not retried"
        );
    }

    #[tokio::test]
    async fn a_403_on_runs_falls_back_to_commit_statuses() {
        let server = MockServer::start().await;
        mount_pr(&server, SHA).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/actions/runs"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/repos/o/r/commits/{SHA}/status")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "state": "success", "sha": SHA, "total_count": 1, "statuses": [{
                    "status": "success", "context": "ci / build (pull_request)",
                    "target_url": "https://forge.example/o/r/actions/runs/3/jobs/0"
                }]
            })))
            .mount(&server)
            .await;
        let (report, fatal) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 100)).await;
        assert!(fatal.is_none(), "{fatal:?}");
        assert_eq!(report.outcome, Outcome::Success);
        assert_eq!(report.checks.len(), 1);
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("Actions runs could not be read")));
    }

    #[tokio::test]
    async fn a_missing_pull_request_ends_the_wait_as_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/9"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "message": "not found"
            })))
            .mount(&server)
            .await;
        let (report, fatal) = wait(&client(&server), "o", "r", 9, &cfg(5_000, 1_000)).await;
        assert_eq!(report.outcome, Outcome::Error);
        assert_eq!(report.head_sha, None);
        assert_eq!(api_status(&fatal.unwrap()), Some(StatusCode::NOT_FOUND));
    }
}
