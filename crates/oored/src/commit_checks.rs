//! Reports build progress to the source: a GitHub check run or a GitLab commit
//! status per platform, with links to the build logs and artifact installs.
//!
//! A build is due for a report while `scm_reported_status` differs from its
//! status, so every transition is picked up however it happened.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat};
use oore_contract::{
    AnalyzerCounts, AnalyzerSeverity, BuildAnalysisResponse, BuildSizeReport, BuildStatus,
    SizeBudget, SizeBudgetMode, StepResult, TargetSizeBudget, pipeline_config::platform_key,
};
use sqlx::{Row, SqlitePool};
use tokio::task::{Id, JoinError, JoinSet};
use tracing::{debug, warn};
use url::Url;

use crate::artifact_sizes::{
    BudgetLimit, BudgetViolation, check_budget, format_delta, format_delta_with, format_size,
    load_size_report,
};
use crate::build_analysis::load_analysis_report;
use crate::build_diagnosis::{RUNNER_STEP_LABELS, numbered_step};
use crate::instance_settings::{
    DEFAULT_ALLOWED_ORIGINS, load_effective_external_access_network_settings,
};
use crate::integrations::{github, gitlab, scm_http_client};
use crate::util::now_unix;

const REPORT_INTERVAL: Duration = Duration::from_secs(2);
/// Builds reported to one source at once.
///
/// GitHub asks for few concurrent writes. It allows 100 concurrent requests,
/// shared by everything the app does, and 900 points a minute, where a write
/// costs 5 (<https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>).
/// Five builds take a small part of the first and get a burst out quickly;
/// a longer burst that reaches the second pauses the source.
const REPORTS_PER_SOURCE: usize = 5;
/// Writes a source may get at once, and the time each one more waits for.
/// GitHub asks for a second between many writes, and allows 80 a minute that
/// make something, so a burst and a minute of the pace stay within that
/// (<https://docs.github.com/en/rest/using-the-rest-api/best-practices-for-using-the-rest-api>).
const WRITE_BURST: u32 = 20;
const WRITE_PACE: Duration = Duration::from_secs(1);
/// Tries for a report the source says is wrong.
const MAX_REPORT_ATTEMPTS: i64 = 6;
/// Tries while GitLab answers that the credential may not report, before Oore
/// takes that as a missing permission. The last is 35 seconds after the first.
const MAX_REFUSED_ATTEMPTS: i64 = 4;
/// Tries while the source does not answer, fails, or gives no access. The
/// last is about a day after the first.
const MAX_OUTAGE_ATTEMPTS: i64 = 34;
const RETRY_BASE_SECS: i64 = 5;
const MAX_RETRY_SECS: i64 = 60 * 60;
/// The wait after a rate limit that does not say how long, as GitHub asks.
/// It doubles while the source keeps limiting.
const RATE_LIMIT_SECS: i64 = 60;
const MAX_RATE_LIMIT_SECS: i64 = 60 * 60;

/// A report the source refused for good, such as a read-only credential.
/// Retrying cannot help, so the build is marked reported at once.
#[derive(Debug)]
pub(crate) struct Refused(pub &'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

/// A report the source calls wrong, such as one for a commit it does not have.
/// Unlike an outage it is not worth trying for long.
#[derive(Debug)]
pub(crate) struct Rejected(pub String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

/// The error of a report that was answered with `status`.
pub(crate) fn failed_report(status: reqwest::StatusCode, message: String) -> anyhow::Error {
    // Access comes back, and so may a server that took too long.
    let may_pass = matches!(status.as_u16(), 401 | 403 | 408 | 409);
    if status.is_client_error() && !may_pass {
        Rejected(message).into()
    } else {
        anyhow::anyhow!(message)
    }
}

/// The source takes no more requests for now, for `wait_secs` if it said so.
/// Nothing is wrong with the report, so this does not count as an attempt.
#[derive(Debug)]
pub(crate) struct RateLimited {
    pub wait_secs: Option<i64>,
}

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the source is limiting requests")
    }
}

impl std::error::Error for RateLimited {}

pub fn start_commit_check_reporter(pool: SqlitePool, encryption_key: Vec<u8>) {
    tokio::spawn(async move {
        let mut reporter = Reporter::new(pool, &encryption_key, &github::api_base_url());
        loop {
            // Reports still running, such as those of a source that does not
            // answer, never hold up the next look for due builds.
            let next_look = tokio::time::sleep(REPORT_INTERVAL);
            tokio::pin!(next_look);
            loop {
                tokio::select! {
                    () = &mut next_look => break,
                    Some(done) = reporter.running.join_next_with_id() => {
                        reporter.finish(done);
                        reporter.start_reports();
                    }
                }
            }
            if let Err(error) = reporter.load_due().await {
                warn!(%error, "commit check reporter failed");
            }
            reporter.start_reports();
        }
    });
}

/// A build due for a report.
struct DueBuild {
    id: String,
    /// The integration it reports to. Empty for a build without a source,
    /// which only has to be marked.
    source: String,
    /// The account on the source. One of them can be suspended while the
    /// others work.
    installation: String,
    /// What it writes to on the source. Builds that share one of these
    /// report one after the other, in the queue's order.
    targets: Vec<String>,
}

/// Spaces out the writes to one GitHub App, after a first burst.
#[derive(Default)]
struct WritePace(Mutex<Option<Instant>>);

impl WritePace {
    /// Takes the next turn, and says how long it is until then.
    fn next_turn(&self) -> Duration {
        let mut paid_until = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let from = paid_until.map_or(now, |until| until.max(now));
        *paid_until = Some(from + WRITE_PACE);
        (from - now).saturating_sub(WRITE_PACE * (WRITE_BURST - 1))
    }

    /// Waits for the turn of the next write.
    async fn turn(&self) {
        tokio::time::sleep(self.next_turn()).await;
    }
}

/// Reports builds, a few at a time per source.
struct Reporter {
    pool: SqlitePool,
    encryption_key: Arc<[u8]>,
    github_api_base_url: Arc<str>,
    /// Builds waiting for their turn: finished ones first, then the oldest.
    queue: Vec<DueBuild>,
    running: JoinSet<ReportOutcome>,
    reporting: HashMap<Id, DueBuild>,
    /// Sources that limit requests: until when, and how often in a row.
    paused: HashMap<String, (i64, u32)>,
    paces: HashMap<String, Arc<WritePace>>,
    /// Installations whose last report failed because of the source.
    down: HashSet<String>,
    /// Installations that took a report again after that.
    recovered: HashSet<String>,
}

enum ReportOutcome {
    /// `sent` unless there was nothing to tell the source.
    Reported {
        sent: bool,
    },
    /// This report cannot be made, or was called wrong.
    Failed,
    /// The source failed, for this report and probably for others.
    SourceDown,
    RateLimited {
        wait_secs: Option<i64>,
    },
}

impl Reporter {
    fn new(pool: SqlitePool, encryption_key: &[u8], github_api_base_url: &str) -> Self {
        Self {
            pool,
            encryption_key: encryption_key.into(),
            github_api_base_url: github_api_base_url.into(),
            queue: Vec::new(),
            running: JoinSet::new(),
            reporting: HashMap::new(),
            paused: HashMap::new(),
            paces: HashMap::new(),
            down: HashSet::new(),
            recovered: HashSet::new(),
        }
    }

    /// Queues every due build that is not being reported.
    async fn load_due(&mut self) -> anyhow::Result<()> {
        // What waits for its next try need not wait for a source that is back.
        for installation in std::mem::take(&mut self.recovered) {
            sqlx::query(
                "UPDATE builds SET scm_report_after = NULL \
                 WHERE scm_reported_status IS NOT status AND scm_report_after IS NOT NULL \
                   AND project_id IN (SELECT p.id FROM projects p \
                     JOIN integration_repositories r ON r.id = p.repository_id \
                     WHERE r.installation_id = ?1)",
            )
            .bind(installation)
            .execute(&self.pool)
            .await?;
        }
        let rows = sqlx::query(
            "SELECT b.id, b.pipeline_id, b.commit_sha, i.id AS source, i.provider, \
                    r.installation_id, \
                    r.id AS repository_id, r.full_name, \
                    CAST(json_extract(w.payload, '$.number') AS INTEGER) AS pr_number \
             FROM builds b \
             LEFT JOIN projects p ON p.id = b.project_id \
             LEFT JOIN integration_repositories r ON r.id = p.repository_id \
             LEFT JOIN integration_installations inst ON inst.id = r.installation_id \
             LEFT JOIN integrations i ON i.id = inst.integration_id \
             LEFT JOIN integration_webhooks w \
               ON w.id = b.webhook_id AND b.trigger_event = 'pull_request' \
             WHERE b.scm_reported_status IS NOT b.status \
               AND (b.scm_report_after IS NULL OR b.scm_report_after <= ?1 \
                    OR b.scm_attempted_status IS NOT b.status) \
             ORDER BY b.status IN ('queued', 'scheduled', 'assigned', 'running'), \
                      b.created_at, b.build_number",
        )
        .bind(now_unix())
        .fetch_all(&self.pool)
        .await?;
        let reporting: HashSet<&str> = self.reporting.values().map(|b| b.id.as_str()).collect();
        self.queue = rows
            .iter()
            .filter(|row| !reporting.contains(row.get::<&str, _>("id")))
            .map(|row| {
                let pipeline: &str = row.get("pipeline_id");
                let commit: Option<&str> = row.get("commit_sha");
                let commit = commit.unwrap_or_default();
                let mut targets = Vec::new();
                if row.get::<Option<&str>, _>("provider") == Some("gitlab") {
                    // GitLab answers 409 to two updates of one commit at once.
                    let repository: &str = row.get("repository_id");
                    targets.push(format!("commit {repository} {commit}"));
                } else {
                    targets.push(format!("check {pipeline} {commit}"));
                    if let Some(number) = row.get::<Option<i64>, _>("pr_number") {
                        targets.push(format!("comment {pipeline} {number}"));
                    }
                }
                DueBuild {
                    id: row.get("id"),
                    source: row.get::<Option<String>, _>("source").unwrap_or_default(),
                    installation: row
                        .get::<Option<String>, _>("installation_id")
                        .unwrap_or_default(),
                    targets,
                }
            })
            .collect();
        Ok(())
    }

    /// Starts the queued builds whose source and targets are free.
    fn start_reports(&mut self) {
        let now = now_unix();
        let mut running: HashMap<String, usize> = HashMap::new();
        let mut taken: HashSet<String> = HashSet::new();
        for build in self.reporting.values() {
            *running.entry(build.source.clone()).or_default() += 1;
            taken.extend(build.targets.iter().cloned());
        }
        for build in std::mem::take(&mut self.queue) {
            let on_source = running.entry(build.source.clone()).or_default();
            let paused = self
                .paused
                .get(&build.source)
                .is_some_and(|(until, _)| *until > now);
            let free = !paused
                && *on_source < REPORTS_PER_SOURCE
                && !build.targets.iter().any(|target| taken.contains(target));
            // Also when it has to wait, so that no newer build overtakes it.
            taken.extend(build.targets.iter().cloned());
            if !free {
                self.queue.push(build);
                continue;
            }
            *on_source += 1;
            let task = self.running.spawn(report_due_build(
                self.pool.clone(),
                self.encryption_key.clone(),
                self.github_api_base_url.clone(),
                self.paces.entry(build.source.clone()).or_default().clone(),
                build.id.clone(),
            ));
            self.reporting.insert(task.id(), build);
        }
    }

    /// Frees a finished report's place, and pauses a source that asked for it.
    fn finish(&mut self, done: Result<(Id, ReportOutcome), JoinError>) {
        let (id, outcome) = match done {
            Ok(done) => done,
            Err(error) => {
                warn!(%error, "build status report stopped");
                (error.id(), ReportOutcome::Failed)
            }
        };
        let Some(DueBuild {
            source,
            installation,
            ..
        }) = self.reporting.remove(&id)
        else {
            return;
        };
        match outcome {
            ReportOutcome::Reported { sent } => {
                if sent && self.down.remove(&installation) {
                    self.recovered.insert(installation);
                }
                // Reports sent before the limit may still succeed during it.
                if self
                    .paused
                    .get(&source)
                    .is_some_and(|(until, _)| *until <= now_unix())
                {
                    self.paused.remove(&source);
                }
            }
            ReportOutcome::Failed => {}
            ReportOutcome::SourceDown => {
                self.down.insert(installation);
            }
            ReportOutcome::RateLimited { wait_secs } => {
                let now = now_unix();
                let (until, times) = self.paused.get(&source).copied().unwrap_or((0, 0));
                // Reports that were running together count as one.
                let times = if until > now { times } else { times + 1 };
                let wait = wait_secs
                    .unwrap_or(RATE_LIMIT_SECS << (times.saturating_sub(1)).min(6))
                    .clamp(1, MAX_RATE_LIMIT_SECS);
                warn!(
                    source,
                    wait, "source limits requests; its status reports wait"
                );
                self.paused.insert(source, (until.max(now + wait), times));
            }
        }
    }
}

/// Reports every due build, and waits for the reports.
#[cfg(test)]
async fn report_due_builds(
    pool: &SqlitePool,
    encryption_key: &[u8],
    github_api_base_url: &str,
) -> anyhow::Result<()> {
    let mut reporter = Reporter::new(pool.clone(), encryption_key, github_api_base_url);
    reporter.load_due().await?;
    reporter.start_reports();
    while let Some(done) = reporter.running.join_next_with_id().await {
        reporter.finish(done);
        reporter.start_reports();
    }
    Ok(())
}

async fn report_due_build(
    pool: SqlitePool,
    encryption_key: Arc<[u8]>,
    github_api_base_url: Arc<str>,
    pace: Arc<WritePace>,
    build_id: String,
) -> ReportOutcome {
    let base_url = &github_api_base_url;
    match try_report_due_build(&pool, &encryption_key, base_url, pace, &build_id).await {
        Ok(outcome) => outcome,
        Err(error) => {
            warn!(%error, build_id, "failed to record a build status report");
            ReportOutcome::Failed
        }
    }
}

async fn try_report_due_build(
    pool: &SqlitePool,
    encryption_key: &[u8],
    github_api_base_url: &str,
    pace: Arc<WritePace>,
    build_id: &str,
) -> anyhow::Result<ReportOutcome> {
    // The build may have moved on while it waited for its turn.
    let Some(row) = sqlx::query(
        "SELECT status, scm_reported_status, \
                iif(scm_attempted_status IS status, scm_report_attempts, 0) AS attempts \
         FROM builds WHERE id = ?1",
    )
    .bind(build_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(ReportOutcome::Reported { sent: false });
    };
    let status: String = row.get("status");
    let reported: Option<String> = row.get("scm_reported_status");
    let attempts: i64 = row.get("attempts");

    let result = report_build(
        pool,
        encryption_key,
        github_api_base_url,
        pace,
        build_id,
        reported.as_deref(),
        attempts + 1,
    )
    .await;
    let (settled, outcome) = match &result {
        Ok(sent) => (true, ReportOutcome::Reported { sent: *sent }),
        Err(error) => {
            if let Some(limit) = error.downcast_ref::<RateLimited>() {
                // Still due: it goes again when the source's pause ends.
                return Ok(ReportOutcome::RateLimited {
                    wait_secs: limit.wait_secs,
                });
            }
            if error.downcast_ref::<Refused>().is_some() {
                warn!(%error, build_id, "source refused the build status report");
                (true, ReportOutcome::Failed)
            } else {
                warn!(%error, build_id, attempt = attempts + 1, "build status report failed");
                let (most, outcome) = if error.is::<Rejected>() {
                    (MAX_REPORT_ATTEMPTS, ReportOutcome::Failed)
                } else {
                    (MAX_OUTAGE_ATTEMPTS, ReportOutcome::SourceDown)
                };
                (attempts + 1 >= most, outcome)
            }
        }
    };
    if settled {
        sqlx::query(
            "UPDATE builds SET scm_reported_status = ?2, scm_report_attempts = 0, \
             scm_report_after = NULL WHERE id = ?1",
        )
        .bind(build_id)
        .bind(&status)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "UPDATE builds SET scm_attempted_status = ?2, scm_report_attempts = ?3, \
             scm_report_after = ?4 WHERE id = ?1",
        )
        .bind(build_id)
        .bind(&status)
        .bind(attempts + 1)
        .bind(now_unix() + (RETRY_BASE_SECS << attempts.min(10)).min(MAX_RETRY_SECS))
        .execute(pool)
        .await?;
    }
    Ok(outcome)
}

/// Where a check reports a build's state: queued, running or a final result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Queued,
    Running,
    Done(BuildStatus),
}

fn phase(status: BuildStatus) -> Phase {
    match status {
        BuildStatus::Queued | BuildStatus::Scheduled | BuildStatus::Assigned => Phase::Queued,
        BuildStatus::Running => Phase::Running,
        terminal => Phase::Done(terminal),
    }
}

fn status_title(build_number: i64, status: BuildStatus) -> String {
    let state = match status {
        BuildStatus::Queued | BuildStatus::Scheduled | BuildStatus::Assigned => "is queued",
        BuildStatus::Running => "is running",
        BuildStatus::Succeeded => "succeeded",
        BuildStatus::Failed => "failed",
        BuildStatus::TimedOut => "timed out",
        BuildStatus::Canceled => "was canceled",
        BuildStatus::Expired => "expired before a runner took it",
    };
    format!("Build #{build_number} {state}")
}

fn platform_label(platform: &str) -> &str {
    match platform {
        "android" => "Android",
        "ios" => "iOS",
        "macos" => "macOS",
        other => other,
    }
}

struct BuildContext {
    build_id: String,
    build_number: i64,
    status: BuildStatus,
    commit_sha: String,
    branch: Option<String>,
    pipeline_id: String,
    pipeline_name: String,
    created_at: i64,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    platforms: Vec<String>,
    /// Platforms left out after the build was queued, when its checks may
    /// have been posted.
    left_out: Vec<String>,
    /// Why, as the build says it.
    left_out_note: String,
    /// The `.oore.yaml` v2 workflow the pipeline builds, from the snapshot.
    workflow: Option<String>,
    /// The steps the runner reported, in the order they ran.
    steps: Vec<StepResult>,
    /// The pipeline's artifact size limits.
    size_budget: SizeBudget,
    /// The size budgets the build's `.oore.yaml` sets, per target. Each is
    /// checked alongside `size_budget`, which stays a floor.
    file_size_budgets: Vec<TargetSizeBudget>,
    provider: String,
    integration_id: String,
    pace: Arc<WritePace>,
    /// Which try of this report it is, from 1.
    attempt: i64,
    host_url: String,
    auth_mode: String,
    installation_external_id: String,
    repository_external_id: String,
    full_name: String,
}

struct ArtifactLink {
    name: String,
    platform: Option<&'static str>,
    install_url: Option<String>,
}

/// One check: a platform of the build, its links, and what it says.
struct PlatformReport {
    platform: String,
    name: String,
    title: String,
    /// The GitLab status description: the title, and any size budget
    /// overrun.
    description: String,
    summary: String,
    details_url: Option<String>,
    /// An artifact is over a size budget that fails the check.
    over_budget: bool,
    /// The build does not make this platform after all.
    left_out: bool,
}

/// Platforms the build was asked to produce, from its config snapshot.
fn snapshot_platforms(snapshot: &serde_json::Value) -> Vec<String> {
    let listed = snapshot
        .get("selected_platforms")
        .or_else(|| snapshot.pointer("/ui_execution_config/platforms"))
        .and_then(|value| value.as_array())
        .map_or_default(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        });
    if listed.is_empty() {
        vec!["android".to_string()]
    } else {
        listed
    }
}

fn artifact_platform(artifact_type: &str, name: &str) -> Option<&'static str> {
    match artifact_type {
        "apk" | "aab" => Some("android"),
        "ipa" => Some("ios"),
        _ => {
            let name = name.to_ascii_lowercase();
            if name.ends_with(".aab") || name.ends_with(".apk") {
                Some("android")
            } else if name.ends_with(".ipa") {
                Some("ios")
            } else {
                None
            }
        }
    }
}

async fn load_context(pool: &SqlitePool, build_id: &str) -> anyhow::Result<Option<BuildContext>> {
    let Some(row) = sqlx::query(
        "SELECT b.id, b.build_number, b.status, b.commit_sha, b.branch, b.pipeline_id, \
                b.config_snapshot, b.step_results, b.created_at, b.started_at, b.finished_at, pl.name AS pipeline_name, \
                pl.size_budget, \
                i.id AS integration_id, i.provider, i.host_url, i.auth_mode, \
                inst.external_id AS installation_external_id, \
                r.external_id AS repository_external_id, r.full_name \
         FROM builds b \
         JOIN pipelines pl ON pl.id = b.pipeline_id \
         JOIN projects p ON p.id = b.project_id \
         JOIN integration_repositories r ON r.id = p.repository_id \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN integrations i ON i.id = inst.integration_id \
         WHERE b.id = ?1 AND i.status IN ('active', 'error') AND i.provider IN ('github', 'gitlab') \
           AND b.commit_sha IS NOT NULL AND b.commit_sha != ''",
    )
    .bind(build_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let status: String = row.get("status");
    let snapshot: String = row.get("config_snapshot");
    let snapshot = serde_json::from_str(&snapshot).unwrap_or(serde_json::Value::Null);
    let steps = row
        .get::<Option<String>, _>("step_results")
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    Ok(Some(BuildContext {
        build_id: row.get("id"),
        build_number: row.get("build_number"),
        status: status
            .parse()
            .map_err(|_| anyhow::anyhow!("build has invalid status {status}"))?,
        commit_sha: row.get("commit_sha"),
        branch: row.get("branch"),
        pipeline_id: row.get("pipeline_id"),
        pipeline_name: row.get("pipeline_name"),
        created_at: row.get("created_at"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
        platforms: snapshot_platforms(&snapshot),
        left_out: snapshot
            .get("left_out_platforms")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default(),
        left_out_note: snapshot
            .get("platform_note")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string(),
        workflow: snapshot
            .get("workflow")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        steps,
        size_budget: row
            .get::<Option<String>, _>("size_budget")
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default(),
        file_size_budgets: snapshot
            .get("file_size_budgets")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default(),
        provider: row.get("provider"),
        integration_id: row.get("integration_id"),
        pace: Arc::default(),
        attempt: 1,
        host_url: row.get("host_url"),
        auth_mode: row.get("auth_mode"),
        installation_external_id: row.get("installation_external_id"),
        repository_external_id: row.get("repository_external_id"),
        full_name: row.get("full_name"),
    }))
}

/// The web UI origin links point at. The local development defaults are
/// left out, since a link to them is useless to anyone reading the check.
pub(crate) async fn frontend_base_url(pool: &SqlitePool) -> Option<Url> {
    let settings = load_effective_external_access_network_settings(pool)
        .await
        .ok()?;
    let origin = github::preferred_frontend_origin(
        &settings.allowed_origins,
        settings.public_url.as_deref(),
    );
    if DEFAULT_ALLOWED_ORIGINS.contains(&origin.as_str()) {
        return None;
    }
    let url = Url::parse(&origin).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

fn web_url(base: &Url, path: &str, install: Option<&str>) -> String {
    let mut url = base.clone();
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    if let Some(artifact_id) = install {
        url.query_pairs_mut().append_pair("install", artifact_id);
    }
    url.into()
}

async fn load_artifacts(
    pool: &SqlitePool,
    base: Option<&Url>,
    build_id: &str,
) -> anyhow::Result<Vec<ArtifactLink>> {
    let rows = sqlx::query(
        "SELECT id, name, artifact_type FROM artifacts \
         WHERE build_id = ?1 AND state = 'available' ORDER BY name",
    )
    .bind(build_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let id: String = row.get("id");
            let name: String = row.get("name");
            let artifact_type: String = row.get("artifact_type");
            let installable = matches!(artifact_type.as_str(), "apk" | "ipa");
            ArtifactLink {
                platform: artifact_platform(&artifact_type, &name),
                install_url: base
                    .filter(|_| installable)
                    .map(|base| web_url(base, &format!("/builds/{build_id}"), Some(&id))),
                name,
            }
        })
        .collect())
}

fn markdown_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(
            character,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' | '!'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Whether an artifact belongs to a platform's check. Artifacts of no known
/// platform belong to a single-platform build's only check.
fn belongs_to(artifact_type: &str, name: &str, platform: &str, single_platform: bool) -> bool {
    match artifact_platform(artifact_type, name) {
        Some(owner) => owner == platform,
        None => single_platform,
    }
}

/// Whether a platform's check enforces the budget on an artifact. An
/// artifact of no known platform could hold back any of them, so every
/// check enforces it.
fn budget_belongs_to(artifact_type: &str, name: &str, platform: &str) -> bool {
    artifact_platform(artifact_type, name).is_none_or(|owner| owner == platform)
}

/// A size budget a platform's check enforces, with the `.oore.yaml` field it
/// came from (`None` for the pipeline's).
#[derive(Clone, Copy)]
struct AppliedBudget<'a> {
    budget: &'a SizeBudget,
    source: Option<&'a str>,
}

/// The size budgets a platform's check enforces. The pipeline's budget is a
/// floor: a repository's `.oore.yaml` can add limits for its target, never
/// remove the pipeline's.
fn platform_budgets<'a>(ctx: &'a BuildContext, platform: &str) -> Vec<AppliedBudget<'a>> {
    let mut budgets = vec![AppliedBudget {
        budget: &ctx.size_budget,
        source: None,
    }];
    budgets.extend(
        ctx.file_size_budgets
            .iter()
            .filter(|target| platform_key(&target.platform) == platform)
            .map(|target| AppliedBudget {
                budget: &target.budget,
                source: Some(target.source.as_str()),
            }),
    );
    budgets
}

/// A limit an artifact went over, with the budget that set it.
struct PlatformViolation<'a> {
    violation: BudgetViolation,
    budget: AppliedBudget<'a>,
}

/// Which budget a violation came from, for the summary table.
fn budget_source_label(source: Option<&str>) -> String {
    match source {
        None => "Pipeline".to_string(),
        Some(source) => format!("`{}`", source.replace('`', "")),
    }
}

/// The strictest mode among the budgets that `violations` came from.
fn strictest_mode(violations: &[PlatformViolation<'_>]) -> SizeBudgetMode {
    if violations
        .iter()
        .any(|v| v.budget.budget.mode == SizeBudgetMode::Fail)
    {
        SizeBudgetMode::Fail
    } else {
        SizeBudgetMode::Warn
    }
}

/// The size of each of a platform's artifacts and its change from the
/// baseline build, as a Markdown section.
fn size_section(
    report: &BuildSizeReport,
    base: Option<&Url>,
    platform: &str,
    single_platform: bool,
) -> Option<String> {
    let rows: Vec<_> = report
        .artifacts
        .iter()
        .filter(|artifact| {
            belongs_to(
                &artifact.artifact_type,
                &artifact.name,
                platform,
                single_platform,
            )
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    let mut section = String::from("\n**App size**");
    match (&report.baseline, &report.base_branch) {
        (Some(baseline), _) => {
            let label = format!("build #{}", baseline.build_number);
            let label = match base {
                Some(base) => format!(
                    "[{label}]({})",
                    web_url(base, &format!("/builds/{}", baseline.build_id), None)
                ),
                None => label,
            };
            section.push_str(&format!(
                " compared with {label} on `{}`\n",
                baseline.branch.replace('`', "")
            ));
        }
        (None, Some(branch)) => section.push_str(&format!(
            "\n\nNo earlier successful build on `{}` to compare with.\n",
            branch.replace('`', "")
        )),
        (None, None) => section.push('\n'),
    }
    section.push_str("\n| Artifact | Size | Change |\n| --- | ---: | ---: |\n");
    for artifact in rows {
        let change = match (artifact.delta_bytes, artifact.baseline_size_bytes) {
            (Some(delta), Some(baseline)) => format_delta(delta, baseline),
            _ if report.baseline.is_some() => "New".to_string(),
            _ => "—".to_string(),
        };
        section.push_str(&format!(
            "| {} | {} | {change} |\n",
            markdown_text(&artifact.name),
            format_size(artifact.size_bytes),
        ));
    }
    Some(section)
}

fn budget_limit_label(limit: BudgetLimit) -> String {
    match limit {
        BudgetLimit::Bytes(bytes) => format!("At most {}", format_size(bytes)),
        BudgetLimit::IncreaseBytes(bytes) => format!("Grows at most {}", format_size(bytes)),
        BudgetLimit::IncreasePercent(percent) => format!("Grows at most {percent}%"),
    }
}

/// What went over the limit: the size for a size limit, the change for an
/// increase limit.
fn budget_actual(violation: &BudgetViolation) -> String {
    match (violation.limit, violation.change) {
        (BudgetLimit::Bytes(_), _) | (_, None) => format_size(violation.size_bytes),
        // Two decimals, so a change just over a limit such as 5% does not
        // read as exactly 5.0%.
        (BudgetLimit::IncreasePercent(_), Some((delta, baseline))) => {
            format_delta_with(delta, baseline, 2)
        }
        (_, Some((delta, baseline))) => format_delta(delta, baseline),
    }
}

/// The size budget result for a platform's artifacts, as a Markdown
/// section. `None` when no rule of any budget covers them.
fn budget_section(
    report: &BuildSizeReport,
    budgets: &[AppliedBudget<'_>],
    violations: &[PlatformViolation<'_>],
    platform: &str,
) -> Option<String> {
    let covered: Vec<_> = report
        .artifacts
        .iter()
        .filter(|artifact| budget_belongs_to(&artifact.artifact_type, &artifact.name, platform))
        .flat_map(|artifact| {
            let kind =
                crate::artifact_sizes::artifact_kind(&artifact.name, &artifact.artifact_type);
            budgets
                .iter()
                .filter_map(move |applied| {
                    applied.budget.rules.iter().find(|rule| rule.kind == kind)
                })
                .map(move |rule| (artifact, rule))
        })
        .collect();
    if covered.is_empty() {
        return None;
    }
    // Artifacts whose increase limits could not apply: nothing in the
    // baseline build to compare them with, or no baseline build at all.
    let mut unmatched: Vec<String> = covered
        .iter()
        .filter(|(artifact, rule)| {
            artifact.delta_bytes.is_none()
                && (rule.max_increase_bytes.is_some() || rule.max_increase_percent.is_some())
        })
        .map(|(artifact, _)| markdown_text(&artifact.name))
        .collect();
    unmatched.dedup();
    let skipped_note = (!unmatched.is_empty()).then(|| {
        format!(
            "\nNothing to compare {} with, so only the max size was checked.\n",
            unmatched.join(", ")
        )
    });
    // Which budgets cover these artifacts, when the build's `.oore.yaml`
    // adds one to the pipeline's.
    let file_sources: Vec<String> = budgets
        .iter()
        .filter_map(|applied| applied.source)
        .map(|source| format!("`{}`", source.replace('`', "")))
        .collect();
    let pipeline_has_rules = budgets
        .iter()
        .any(|applied| applied.source.is_none() && !applied.budget.rules.is_empty());
    let source_note = (!file_sources.is_empty()).then(|| {
        if pipeline_has_rules {
            format!(
                "\nChecked against the pipeline's size budget and {} in the build's `.oore.yaml`.\n",
                file_sources.join(", ")
            )
        } else {
            format!(
                "\nSet by {} in the build's `.oore.yaml`.\n",
                file_sources.join(", ")
            )
        }
    });
    if violations.is_empty() {
        let mut section = String::from("\n**Size budget**: every artifact is within the budget.\n");
        if let Some(note) = &source_note {
            section.push_str(note);
        }
        if let Some(note) = &skipped_note {
            section.push_str(note);
        }
        return Some(section);
    }
    let mode = strictest_mode(violations);
    let mut section = match mode {
        SizeBudgetMode::Fail => String::from("\n**Size budget exceeded**\n"),
        SizeBudgetMode::Warn => String::from(
            "\n**Size budget warning**\n\nThe budget only warns, so the check keeps its result.\n",
        ),
    };
    if let Some(note) = &source_note {
        section.push_str(note);
    }
    if let Some(note) = &skipped_note {
        section.push_str(note);
    }
    // With more than one budget, each row says which one it broke.
    let by_source = !file_sources.is_empty();
    if by_source {
        section.push_str("\n| Artifact | Limit | Actual | Budget |\n| --- | --- | ---: | --- |\n");
    } else {
        section.push_str("\n| Artifact | Limit | Actual |\n| --- | --- | ---: |\n");
    }
    for item in violations {
        let violation = &item.violation;
        section.push_str(&format!(
            "| {} | {} | {} |",
            markdown_text(&violation.name),
            budget_limit_label(violation.limit),
            budget_actual(violation),
        ));
        if by_source {
            let mut label = budget_source_label(item.budget.source);
            if mode == SizeBudgetMode::Fail && item.budget.budget.mode == SizeBudgetMode::Warn {
                label.push_str(" (warns only)");
            }
            section.push_str(&format!(" {label} |"));
        }
        section.push('\n');
    }
    Some(section)
}

/// The longest description GitLab keeps for a commit status.
const MAX_GITLAB_DESCRIPTION_CHARS: usize = 255;

/// The GitLab status description: the title, and the first artifact over
/// the size budget.
fn status_description(
    title: &str,
    mode: SizeBudgetMode,
    violations: &[&BudgetViolation],
    analysis: Option<&BuildAnalysisResponse>,
) -> String {
    let mut description = title.to_string();
    if let Some(first) = violations.first() {
        let label = match mode {
            SizeBudgetMode::Fail => "over the size budget",
            SizeBudgetMode::Warn => "size budget warning",
        };
        description.push_str(&format!(
            " · {label}: {} {}",
            first.name,
            budget_actual(first)
        ));
        if violations.len() > 1 {
            description.push_str(&format!(" and {} more", violations.len() - 1));
        }
    }
    if let Some(analyzer) = analysis.and_then(analyzer_description) {
        description.push_str(&format!(" · {analyzer}"));
    }
    if description.chars().count() > MAX_GITLAB_DESCRIPTION_CHARS {
        description = description
            .chars()
            .take(MAX_GITLAB_DESCRIPTION_CHARS - 1)
            .collect();
        description.push('…');
    }
    description
}

fn count_label(count: i64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A count's change from the baseline, such as `+2`.
fn count_delta(count: i64, baseline: Option<i64>) -> Option<String> {
    let delta = count - baseline?;
    Some(match delta {
        0 => "0".to_string(),
        delta if delta > 0 => format!("+{delta}"),
        delta => format!("−{}", delta.unsigned_abs()),
    })
}

/// The analyzer part of a GitLab status description, such as
/// `analyzer: 1 error (+1), 3 warnings (+2)`.
fn analyzer_description(response: &BuildAnalysisResponse) -> Option<String> {
    let counts = response.analysis.as_ref()?.counts;
    let base = response.baseline.as_ref().map(|baseline| baseline.counts);
    let part = |count: i64, baseline: Option<i64>, one: &str, many: &str| {
        let mut text = count_label(count, one, many);
        if let Some(delta) = count_delta(count, baseline) {
            text.push_str(&format!(" ({delta})"));
        }
        text
    };
    Some(format!(
        "analyzer: {}, {}",
        part(counts.errors, base.map(|b| b.errors), "error", "errors"),
        part(
            counts.warnings,
            base.map(|b| b.warnings),
            "warning",
            "warnings"
        ),
    ))
}

/// Diagnostics listed in the check summary.
const MAX_LISTED_DIAGNOSTICS: usize = 5;

/// The build's `dart analyze` counts, their change from the baseline build
/// and the most severe diagnostics, as a Markdown section.
fn analysis_section(response: &BuildAnalysisResponse, base: Option<&Url>) -> Option<String> {
    let analysis = response.analysis.as_ref()?;
    let mut section = String::from("\n**Analyzer**");
    match (&response.baseline, &response.base_branch) {
        (Some(baseline), _) => {
            let label = format!("build #{}", baseline.build_number);
            let label = match base {
                Some(base) => format!(
                    "[{label}]({})",
                    web_url(base, &format!("/builds/{}", baseline.build_id), None)
                ),
                None => label,
            };
            section.push_str(&format!(
                " compared with {label} on `{}`\n",
                baseline.branch.replace('`', "")
            ));
        }
        (None, Some(branch)) => section.push_str(&format!(
            "\n\nNo earlier successful build on `{}` reported an analysis to compare with.\n",
            branch.replace('`', "")
        )),
        (None, None) => section.push('\n'),
    }
    let base_counts: Option<AnalyzerCounts> =
        response.baseline.as_ref().map(|baseline| baseline.counts);
    section.push_str("\n| Severity | Count | Change |\n| --- | ---: | ---: |\n");
    for (label, count, baseline) in [
        (
            "Errors",
            analysis.counts.errors,
            base_counts.map(|b| b.errors),
        ),
        (
            "Warnings",
            analysis.counts.warnings,
            base_counts.map(|b| b.warnings),
        ),
        ("Infos", analysis.counts.infos, base_counts.map(|b| b.infos)),
    ] {
        section.push_str(&format!(
            "| {label} | {count} | {} |\n",
            count_delta(count, baseline).unwrap_or_else(|| "—".to_string())
        ));
    }
    if !analysis.diagnostics.is_empty() {
        section.push('\n');
        for diagnostic in analysis.diagnostics.iter().take(MAX_LISTED_DIAGNOSTICS) {
            let severity = match diagnostic.severity {
                AnalyzerSeverity::Error => "Error",
                AnalyzerSeverity::Warning => "Warning",
                AnalyzerSeverity::Info => "Info",
            };
            let location = if diagnostic.file.is_empty() {
                String::new()
            } else {
                format!(
                    " `{}:{}`",
                    diagnostic.file.replace('`', ""),
                    diagnostic.line
                )
            };
            section.push_str(&format!(
                "- {severity}{location} {} (`{}`)\n",
                markdown_text(&diagnostic.message),
                diagnostic.code.replace('`', "")
            ));
        }
        let total = analysis.counts.errors + analysis.counts.warnings + analysis.counts.infos;
        let listed = analysis.diagnostics.len().min(MAX_LISTED_DIAGNOSTICS) as i64;
        match total - listed {
            more if more <= 0 => {}
            1 => section.push_str(
                "\n1 more diagnostic is not shown. Run `dart analyze` on the commit to see them all.\n",
            ),
            more => section.push_str(&format!(
                "\n{more} more diagnostics are not shown. Run `dart analyze` on the commit to see them all.\n"
            )),
        }
    }
    Some(section)
}

/// At most this many steps are listed, to stay well inside the check
/// summary limit.
const MAX_LISTED_STEPS: usize = 50;
const MAX_TITLE_STEP_CHARS: usize = 60;

/// Whether the build ran a `.oore.yaml` v2 plan, whose steps have names worth
/// showing. A pipeline that picks a workflow builds v2. Otherwise the runner's
/// reports tell: v1 commands are named by stage and number, v2 steps by the
/// file. Builds that stopped in the runner's own steps keep the v1 output.
fn has_named_steps(ctx: &BuildContext) -> bool {
    ctx.workflow.is_some()
        || (!ctx
            .steps
            .iter()
            .any(|step| numbered_step(&step.name).is_some())
            && ctx.steps.iter().any(|step| {
                !RUNNER_STEP_LABELS
                    .iter()
                    .any(|(name, _)| *name == step.name)
            }))
}

/// The step a failed build stopped at.
fn failed_step(steps: &[StepResult]) -> Option<&StepResult> {
    steps.iter().find(|step| step.status == "failed")
}

fn title_step_name(name: &str) -> String {
    let name = name.trim();
    if name.chars().count() <= MAX_TITLE_STEP_CHARS {
        return name.to_string();
    }
    let mut short: String = name.chars().take(MAX_TITLE_STEP_CHARS - 1).collect();
    short.push('…');
    short
}

/// The check title: the build's state, and for a v2 build that failed, the
/// step it failed at.
fn check_title(ctx: &BuildContext, named_steps: bool) -> String {
    let title = status_title(ctx.build_number, ctx.status);
    if !named_steps || !matches!(ctx.status, BuildStatus::Failed | BuildStatus::TimedOut) {
        return title;
    }
    match failed_step(&ctx.steps) {
        Some(step) => format!("{title} at {}", title_step_name(&step.name)),
        None => title,
    }
}

fn format_duration(duration_ms: i64) -> String {
    let secs = duration_ms.max(0) / 1000;
    match secs {
        0 if duration_ms < 1000 => "<1s".to_string(),
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60),
    }
}

fn step_result_label(status: &str) -> String {
    match status {
        "succeeded" => "Passed".to_string(),
        "failed" => "**Failed**".to_string(),
        "skipped" => "Skipped".to_string(),
        "canceled" | "cancelled" => "Canceled".to_string(),
        other => markdown_text(other),
    }
}

/// The build's steps by name, with their results, as a Markdown section.
fn steps_section(steps: &[StepResult]) -> Option<String> {
    if steps.is_empty() {
        return None;
    }
    let failed = steps.iter().position(|step| step.status == "failed");
    let mut section =
        String::from("\n**Steps**\n\n| Step | Result | Duration |\n| --- | --- | ---: |\n");
    for (index, step) in steps.iter().enumerate().take(MAX_LISTED_STEPS) {
        let name = markdown_text(step.name.trim());
        let name = if failed == Some(index) {
            format!("**{name}**")
        } else {
            name
        };
        section.push_str(&format!(
            "| {name} | {} | {} |\n",
            step_result_label(&step.status),
            format_duration(step.duration_ms),
        ));
    }
    if steps.len() > MAX_LISTED_STEPS {
        section.push_str(&format!(
            "\n{} more steps are listed with the build.\n",
            steps.len() - MAX_LISTED_STEPS
        ));
    }
    Some(section)
}

fn platform_reports(
    ctx: &BuildContext,
    base: Option<&Url>,
    artifacts: &[ArtifactLink],
    sizes: Option<&BuildSizeReport>,
    analysis: Option<&BuildAnalysisResponse>,
) -> Vec<PlatformReport> {
    let build_url = base.map(|base| web_url(base, &format!("/builds/{}", ctx.build_id), None));
    let named_steps = has_named_steps(ctx);
    let title = check_title(ctx, named_steps);
    let single_platform = ctx.platforms.len() == 1;
    ctx.platforms
        .iter()
        .map(|platform| {
            let budgets = platform_budgets(ctx, platform);
            let platform_violations: Vec<PlatformViolation<'_>> = sizes.map_or_default(|sizes| {
                budgets
                    .iter()
                    .flat_map(|applied| {
                        check_budget(sizes, applied.budget)
                            .into_iter()
                            .filter(|violation| {
                                budget_belongs_to(
                                    &violation.artifact_type,
                                    &violation.name,
                                    platform,
                                )
                            })
                            .map(|violation| PlatformViolation {
                                violation,
                                budget: *applied,
                            })
                    })
                    .collect()
            });
            let mode = strictest_mode(&platform_violations);
            // The budget fails the check, never the build.
            let over_budget = mode == SizeBudgetMode::Fail && !platform_violations.is_empty();
            let violation_refs: Vec<&BudgetViolation> =
                platform_violations.iter().map(|v| &v.violation).collect();
            let description = status_description(&title, mode, &violation_refs, analysis);
            let title = if over_budget {
                format!("{title} but is over the size budget")
            } else {
                title.clone()
            };

            let platform_artifacts: Vec<&ArtifactLink> = artifacts
                .iter()
                .filter(|artifact| match artifact.platform {
                    Some(owner) => owner == platform,
                    None => single_platform,
                })
                .collect();

            let mut summary = format!(
                "**{}** for `{}`",
                markdown_text(&title),
                ctx.commit_sha.chars().take(12).collect::<String>()
            );
            if let Some(branch) = &ctx.branch {
                summary.push_str(&format!(" on `{}`", branch.replace('`', "")));
            }
            summary.push_str(".\n");
            if let Some(workflow) = &ctx.workflow {
                summary.push_str(&format!("\nWorkflow `{}`\n", workflow.replace('`', "")));
            }
            if let Some(build_url) = &build_url {
                summary.push_str(&format!("\n[View build and logs]({build_url})\n"));
            }
            if !platform_artifacts.is_empty() {
                summary.push_str("\n**Artifacts**\n\n");
                for artifact in &platform_artifacts {
                    match &artifact.install_url {
                        Some(url) => summary.push_str(&format!(
                            "- {} · [Install on a device]({url})\n",
                            markdown_text(&artifact.name)
                        )),
                        None => summary.push_str(&format!("- {}\n", markdown_text(&artifact.name))),
                    }
                }
            }

            if let Some(section) =
                sizes.and_then(|sizes| size_section(sizes, base, platform, single_platform))
            {
                summary.push_str(&section);
            }
            match sizes {
                Some(sizes) => {
                    if let Some(section) =
                        budget_section(sizes, &budgets, &platform_violations, platform)
                    {
                        summary.push_str(&section);
                    }
                }
                // The sizes could not be loaded. The check keeps its result,
                // but says the budget went unchecked.
                None if ctx.status == BuildStatus::Succeeded
                    && budgets
                        .iter()
                        .any(|applied| !applied.budget.rules.is_empty()) =>
                {
                    summary.push_str("\n**The size budget could not be checked.**\n");
                }
                None => {}
            }

            if let Some(section) = analysis.and_then(|analysis| analysis_section(analysis, base)) {
                summary.push_str(&section);
            }

            if named_steps && let Some(section) = steps_section(&ctx.steps) {
                summary.push_str(&section);
            }

            // A successful build links straight to its one install, a failed
            // or running one to its logs.
            let installs: Vec<&String> = platform_artifacts
                .iter()
                .filter_map(|artifact| artifact.install_url.as_ref())
                .collect();
            let details_url = match (ctx.status, installs.as_slice()) {
                (BuildStatus::Succeeded, [only]) => Some((*only).clone()),
                _ => build_url.clone(),
            };

            PlatformReport {
                platform: platform.clone(),
                name: format!("{} ({})", ctx.pipeline_name, platform_label(platform)),
                description,
                title,
                summary,
                details_url,
                over_budget,
                left_out: false,
            }
        })
        .collect()
}

/// Ends the checks of platforms that were left out after the build was
/// queued, which would otherwise stay queued on the commit. Only checks this
/// build posted: another build may have made the platform.
///
/// They end as canceled, not as skipped, which GitHub counts as passed where
/// a branch requires the check
/// (<https://docs.github.com/en/pull-requests/collaborating-with-pull-requests/collaborating-on-repositories-with-code-quality-features/troubleshooting-required-status-checks>).
async fn left_out_reports(
    pool: &SqlitePool,
    ctx: &BuildContext,
    base: Option<&Url>,
) -> anyhow::Result<Vec<PlatformReport>> {
    let mut reports = Vec::new();
    for platform in &ctx.left_out {
        let posted: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM scm_check_runs WHERE pipeline_id = ?1 \
             AND commit_sha = ?2 AND platform = ?3 AND build_id = ?4)",
        )
        .bind(&ctx.pipeline_id)
        .bind(&ctx.commit_sha)
        .bind(platform)
        .bind(&ctx.build_id)
        .fetch_one(pool)
        .await?;
        if !posted {
            continue;
        }
        let title = format!("Build #{} left this platform out", ctx.build_number);
        reports.push(PlatformReport {
            platform: platform.clone(),
            name: format!("{} ({})", ctx.pipeline_name, platform_label(platform)),
            description: title.clone(),
            summary: format!("{}.\n", ctx.left_out_note),
            title,
            details_url: base.map(|base| web_url(base, &format!("/builds/{}", ctx.build_id), None)),
            over_budget: false,
            left_out: true,
        });
    }
    Ok(reports)
}

fn rfc3339(timestamp: i64) -> Option<String> {
    DateTime::from_timestamp(timestamp, 0)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// The most GitHub takes for a check run's summary and for a comment. Above
/// that it answers 422, however often the same report is sent.
/// <https://docs.github.com/en/rest/checks/runs#create-a-check-run>
const MAX_GITHUB_SUMMARY_CHARS: usize = 65_535;
const MAX_GITHUB_COMMENT_CHARS: usize = 65_536;
const CUT_NOTE: &str = "\n\n**This report was cut short.** It is longer than GitHub accepts. \
     The build in Oore has all of it.\n";

/// `text` when GitHub takes it whole. Otherwise the lines of it that fit in
/// `limit` together with a note that the rest was cut. The limit is in
/// characters and this counts bytes, which are never fewer.
fn cut_for_github(text: &str, limit: usize) -> Cow<'_, str> {
    if text.len() <= limit {
        return Cow::Borrowed(text);
    }
    let mut end = limit.saturating_sub(CUT_NOTE.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // Whole lines, so that no table row or link is cut in half.
    let end = text[..end].rfind('\n').unwrap_or(end);
    Cow::Owned(format!("{}{CUT_NOTE}", &text[..end]))
}

fn github_check_run(ctx: &BuildContext, report: &PlatformReport) -> serde_json::Value {
    let mut run = serde_json::json!({
        "name": report.name,
        "head_sha": ctx.commit_sha,
        "external_id": ctx.build_id,
        "output": {
            "title": report.title,
            "summary": cut_for_github(&report.summary, MAX_GITHUB_SUMMARY_CHARS),
        },
    });
    if let Some(details_url) = &report.details_url {
        run["details_url"] = details_url.as_str().into();
    }
    if report.left_out {
        run["status"] = "completed".into();
        run["conclusion"] = "cancelled".into();
        return run;
    }
    match phase(ctx.status) {
        Phase::Queued => run["status"] = "queued".into(),
        Phase::Running => run["status"] = "in_progress".into(),
        Phase::Done(status) => {
            run["status"] = "completed".into();
            run["conclusion"] = match status {
                BuildStatus::Succeeded if report.over_budget => "failure",
                BuildStatus::Succeeded => "success",
                BuildStatus::TimedOut => "timed_out",
                BuildStatus::Failed => "failure",
                _ => "cancelled",
            }
            .into();
            if let Some(completed_at) = rfc3339(ctx.finished_at.unwrap_or_else(now_unix)) {
                run["completed_at"] = completed_at.into();
            }
        }
    }
    if let Some(started_at) = ctx.started_at.and_then(rfc3339) {
        run["started_at"] = started_at.into();
    }
    run
}

fn gitlab_state(status: BuildStatus, over_budget: bool) -> &'static str {
    match phase(status) {
        Phase::Queued => "pending",
        Phase::Running => "running",
        Phase::Done(BuildStatus::Succeeded) if over_budget => "failed",
        Phase::Done(BuildStatus::Succeeded) => "success",
        Phase::Done(BuildStatus::Failed | BuildStatus::TimedOut) => "failed",
        Phase::Done(_) => "canceled",
    }
}

/// Tells the source about the build's status. False when it has nothing to say.
async fn report_build(
    pool: &SqlitePool,
    encryption_key: &[u8],
    github_api_base_url: &str,
    pace: Arc<WritePace>,
    build_id: &str,
    reported: Option<&str>,
    attempt: i64,
) -> anyhow::Result<bool> {
    let Some(mut ctx) = load_context(pool, build_id).await? else {
        return Ok(false);
    };
    ctx.pace = pace;
    ctx.attempt = attempt;
    // Queued, scheduled and assigned all read as queued on the source.
    let reported_phase = reported
        .and_then(|status| status.parse::<BuildStatus>().ok())
        .map(phase);
    if reported_phase == Some(phase(ctx.status)) {
        return Ok(false);
    }
    // Retention expires finished builds. The source keeps their result.
    if ctx.status == BuildStatus::Expired && matches!(reported_phase, Some(Phase::Done(_))) {
        return Ok(false);
    }

    let base = frontend_base_url(pool).await;
    let artifacts = if ctx.status.is_terminal() {
        load_artifacts(pool, base.as_ref(), &ctx.build_id).await?
    } else {
        Vec::new()
    };
    // Sizes only mean something for a build that finished its work.
    // A failed size lookup must not hold back the build's result.
    let sizes = if ctx.status == BuildStatus::Succeeded {
        load_size_report(pool, &ctx.build_id)
            .await
            .unwrap_or_else(|error| {
                warn!(%error, build_id = %ctx.build_id, "failed to load artifact sizes for the check");
                None
            })
    } else {
        None
    };
    // The analyzer runs after failed builds too. Like sizes, a failed
    // lookup only leaves the section out.
    let analysis = if matches!(ctx.status, BuildStatus::Succeeded | BuildStatus::Failed) {
        load_analysis_report(pool, &ctx.build_id)
            .await
            .unwrap_or_else(|error| {
                warn!(%error, build_id = %ctx.build_id, "failed to load the analysis for the check");
                None
            })
    } else {
        None
    };
    let mut reports = platform_reports(
        &ctx,
        base.as_ref(),
        &artifacts,
        sizes.as_ref(),
        analysis.as_ref(),
    );
    reports.extend(left_out_reports(pool, &ctx, base.as_ref()).await?);

    match ctx.provider.as_str() {
        "github" => {
            let client = scm_http_client().map_err(|e| anyhow::anyhow!(e))?;
            let (integration, installation) = (&ctx.integration_id, &ctx.installation_external_id);
            let (ctx, reports, artifacts) = (&ctx, &reports, &artifacts);
            github::with_installation_token(
                pool,
                encryption_key,
                integration,
                installation,
                |token| async move {
                    report_github(pool, client, github_api_base_url, &token, ctx, reports).await
                },
            )
            .await?;
            if ctx.status.is_terminal()
                && let Err(error) = github::with_installation_token(
                    pool,
                    encryption_key,
                    integration,
                    installation,
                    |token| async move {
                        report_pr_comment(pool, client, github_api_base_url, &token, ctx, artifacts)
                            .await
                    },
                )
                .await
            {
                // A missing permission must not fail the checks, which did post.
                // After an outage or a limit the comment goes again with them,
                // and a few times when GitHub calls it wrong: a 404 may pass.
                let last = error.is::<Rejected>() && ctx.attempt >= MAX_REPORT_ATTEMPTS;
                if !last && !error.is::<Refused>() {
                    return Err(error);
                }
                warn!(%error, build_id = %ctx.build_id, "failed to update the pull request comment");
            }
            Ok(true)
        }
        "gitlab" => {
            for report in &reports {
                let name = format!("Oore: {}", report.name);
                // GitLab finds a status by its name, so it needs no id.
                if let CheckOwner::Newer = check_owner(pool, &ctx, &report.platform).await? {
                    continue;
                }
                gitlab::set_commit_status(
                    pool,
                    encryption_key,
                    &ctx.integration_id,
                    &ctx.host_url,
                    &ctx.auth_mode,
                    &ctx.repository_external_id,
                    &gitlab::CommitStatus {
                        sha: &ctx.commit_sha,
                        state: if report.left_out {
                            "canceled"
                        } else {
                            gitlab_state(ctx.status, report.over_budget)
                        },
                        name: &name,
                        git_ref: ctx.branch.as_deref(),
                        target_url: report.details_url.as_deref(),
                        description: &report.description,
                        last_try: ctx.attempt >= MAX_REFUSED_ATTEMPTS,
                    },
                )
                .await?;
                record_check_owner(pool, &ctx, &report.platform, &name).await?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The pull request a webhook build was made for.
async fn pull_request_number(pool: &SqlitePool, build_id: &str) -> anyhow::Result<Option<i64>> {
    Ok(sqlx::query_scalar::<_, Option<i64>>(
        "SELECT CAST(json_extract(w.payload, '$.number') AS INTEGER) \
         FROM builds b JOIN integration_webhooks w ON w.id = b.webhook_id \
         WHERE b.id = ?1 AND b.trigger_event = 'pull_request'",
    )
    .bind(build_id)
    .fetch_optional(pool)
    .await?
    .flatten())
}

/// The hidden line a pipeline's comment starts with.
fn pr_comment_marker(pipeline_id: &str) -> String {
    format!("<!-- oore-pr-comment:{pipeline_id} -->")
}

/// The pull request comment: the build's result and one install link per
/// installable file, so reviewers do not have to open the checks.
fn pr_comment_body(ctx: &BuildContext, base: Option<&Url>, artifacts: &[ArtifactLink]) -> String {
    let status = match ctx.status {
        BuildStatus::Succeeded => "succeeded",
        BuildStatus::Failed => "failed",
        BuildStatus::Canceled => "was canceled",
        BuildStatus::TimedOut => "timed out",
        _ => "finished",
    };
    let build_link = base
        .map(|base| web_url(base, &format!("/builds/{}", ctx.build_id), None))
        .map(|url| format!("[#{}]({url})", ctx.build_number))
        .unwrap_or_else(|| format!("#{}", ctx.build_number));
    let short_sha: String = ctx.commit_sha.chars().take(7).collect();
    let mut body = format!(
        "{}\n**Oore · {}**: build {build_link} {status} for {short_sha}.\n",
        pr_comment_marker(&ctx.pipeline_id),
        markdown_text(&ctx.pipeline_name),
    );
    let installs: Vec<(&ArtifactLink, &String)> = artifacts
        .iter()
        .filter_map(|artifact| artifact.install_url.as_ref().map(|url| (artifact, url)))
        .collect();
    if installs.is_empty() {
        if ctx.status == BuildStatus::Succeeded {
            body.push_str("\nNothing in this build installs on a device.\n");
        }
    } else {
        body.push_str("\n| Platform | Install |\n| --- | --- |\n");
        for (artifact, url) in installs {
            body.push_str(&format!(
                "| {} | [{}]({url}) |\n",
                platform_label(artifact.platform.unwrap_or("android")),
                markdown_text(&artifact.name),
            ));
        }
        body.push_str(
            "\nOpen a link on the phone, or open it on a computer and scan the code shown there.\n",
        );
    }
    body.push_str("\n<sub>Updated by Oore with each new build of this pull request.</sub>\n");
    body
}

async fn report_pr_comment(
    pool: &SqlitePool,
    client: &reqwest::Client,
    api_base_url: &str,
    token: &str,
    ctx: &BuildContext,
    artifacts: &[ArtifactLink],
) -> anyhow::Result<()> {
    let Some(pr_number) = pull_request_number(pool, &ctx.build_id).await? else {
        return Ok(());
    };
    let existing = sqlx::query(
        "SELECT c.external_id, c.updated_at, owner.created_at AS owner_created_at, \
                owner.build_number AS owner_number FROM scm_pr_comments c \
         LEFT JOIN builds owner ON owner.id = c.build_id \
         WHERE c.pipeline_id = ?1 AND c.repository_full_name = ?2 AND c.pr_number = ?3",
    )
    .bind(&ctx.pipeline_id)
    .bind(&ctx.full_name)
    .bind(pr_number)
    .fetch_optional(pool)
    .await?;
    // An older build finishing late leaves a newer build's comment alone.
    if existing
        .as_ref()
        .is_some_and(|row| owner_is_newer(row, ctx))
    {
        return Ok(());
    }
    let existing_id = match existing {
        Some(row) if row.get::<&str, _>("external_id") == OUTCOME_UNKNOWN => {
            github::find_pr_comment(
                client,
                api_base_url,
                token,
                &ctx.full_name,
                pr_number,
                &pr_comment_marker(&ctx.pipeline_id),
                row.get("updated_at"),
            )
            .await?
        }
        row => row.map(|row| row.get("external_id")),
    };
    if existing_id.is_none() {
        record_pr_comment(pool, ctx, pr_number, OUTCOME_UNKNOWN, None).await?;
    }
    let base = frontend_base_url(pool).await;
    let body = pr_comment_body(ctx, base.as_ref(), artifacts);
    let body = cut_for_github(&body, MAX_GITHUB_COMMENT_CHARS);
    ctx.pace.turn().await;
    let id = github::upsert_pr_comment(
        client,
        api_base_url,
        token,
        &ctx.full_name,
        pr_number,
        existing_id.as_deref(),
        &body,
    )
    .await?;
    record_pr_comment(pool, ctx, pr_number, &id, Some(&ctx.build_id)).await
}

async fn record_pr_comment(
    pool: &SqlitePool,
    ctx: &BuildContext,
    pr_number: i64,
    external_id: &str,
    build_id: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO scm_pr_comments (pipeline_id, repository_full_name, pr_number, external_id, build_id, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (pipeline_id, repository_full_name, pr_number) DO UPDATE SET \
           external_id = excluded.external_id, build_id = excluded.build_id, updated_at = excluded.updated_at",
    )
    .bind(&ctx.pipeline_id)
    .bind(&ctx.full_name)
    .bind(pr_number)
    .bind(external_id)
    .bind(build_id)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

/// Recorded as the id of a check or comment just before asking GitHub to make
/// it. Still there later, GitHub may have made it without us hearing its id,
/// because the call timed out or the daemon stopped. It is then looked up, so
/// that there are never two.
const OUTCOME_UNKNOWN: &str = "";

/// Whether the build that last wrote something is newer than this one. Build
/// numbers tell apart builds made within one second.
fn owner_is_newer(row: &sqlx::sqlite::SqliteRow, ctx: &BuildContext) -> bool {
    let created_at: Option<i64> = row.get("owner_created_at");
    let number: Option<i64> = row.get("owner_number");
    created_at
        .zip(number)
        .is_some_and(|owner| owner > (ctx.created_at, ctx.build_number))
}

/// Who reports a platform's check for a pipeline and commit. The newest
/// build owns it, so an older build finishing late does not overwrite a rerun.
enum CheckOwner {
    /// A newer build reported this check; leave it alone.
    Newer,
    /// This build may report, updating the existing check if there is one.
    This(Option<String>),
    /// This build may report. GitHub was asked to make the check for the given
    /// build, and whether it did is not known.
    Unknown(Option<String>),
}

async fn check_owner(
    pool: &SqlitePool,
    ctx: &BuildContext,
    platform: &str,
) -> anyhow::Result<CheckOwner> {
    let Some(row) = sqlx::query(
        "SELECT c.external_id, c.build_id, owner.created_at AS owner_created_at, \
                owner.build_number AS owner_number \
         FROM scm_check_runs c LEFT JOIN builds owner ON owner.id = c.build_id \
         WHERE c.pipeline_id = ?1 AND c.commit_sha = ?2 AND c.platform = ?3",
    )
    .bind(&ctx.pipeline_id)
    .bind(&ctx.commit_sha)
    .bind(platform)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(CheckOwner::This(None));
    };
    if owner_is_newer(&row, ctx) {
        debug!(build_id = %ctx.build_id, "a newer build owns this check");
        return Ok(CheckOwner::Newer);
    }
    let external_id: String = row.get("external_id");
    if external_id == OUTCOME_UNKNOWN {
        return Ok(CheckOwner::Unknown(row.get("build_id")));
    }
    Ok(CheckOwner::This(Some(external_id)))
}

async fn record_check_owner(
    pool: &SqlitePool,
    ctx: &BuildContext,
    platform: &str,
    external_id: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO scm_check_runs (pipeline_id, commit_sha, platform, external_id, build_id, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (pipeline_id, commit_sha, platform) DO UPDATE SET \
             external_id = excluded.external_id, build_id = excluded.build_id, \
             updated_at = excluded.updated_at",
    )
    .bind(&ctx.pipeline_id)
    .bind(&ctx.commit_sha)
    .bind(platform)
    .bind(external_id)
    .bind(&ctx.build_id)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

/// Create or update one check run per platform the build owns.
async fn report_github(
    pool: &SqlitePool,
    client: &reqwest::Client,
    api_base_url: &str,
    token: &str,
    ctx: &BuildContext,
    reports: &[PlatformReport],
) -> anyhow::Result<()> {
    for report in reports {
        let existing_id = match check_owner(pool, ctx, &report.platform).await? {
            CheckOwner::Newer => continue,
            CheckOwner::This(existing_id) => existing_id,
            CheckOwner::Unknown(made_for) => {
                github::find_check_run(
                    client,
                    api_base_url,
                    token,
                    &ctx.full_name,
                    &ctx.commit_sha,
                    &report.name,
                    &[Some(ctx.build_id.as_str()), made_for.as_deref()],
                )
                .await?
            }
        };
        if existing_id.is_none() {
            record_check_owner(pool, ctx, &report.platform, OUTCOME_UNKNOWN).await?;
        }
        ctx.pace.turn().await;
        let check_run_id = github::upsert_check_run(
            client,
            api_base_url,
            token,
            &ctx.full_name,
            existing_id.as_deref(),
            &github_check_run(ctx, report),
        )
        .await?;
        record_check_owner(pool, ctx, &report.platform, &check_run_id).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::store::test_db::TestSql as _;

    use super::*;

    #[test]
    fn a_report_longer_than_github_takes_is_cut_at_a_line_and_says_so() {
        let short = "one line\n";
        assert_eq!(cut_for_github(short, MAX_GITHUB_SUMMARY_CHARS), short);

        // Two bytes a character, so a cut by characters would be too long.
        let line = format!("- {}\n", "é".repeat(60));
        let long = line.repeat(1_000);
        let cut = cut_for_github(&long, MAX_GITHUB_SUMMARY_CHARS);
        assert!(cut.len() <= MAX_GITHUB_SUMMARY_CHARS, "{}", cut.len());
        assert!(cut.len() > MAX_GITHUB_SUMMARY_CHARS - 2 * line.len());
        let kept = cut.strip_suffix(CUT_NOTE).expect("the note ends it");
        assert!(kept.ends_with('é'), "no line is cut in half");
        assert!(long.starts_with(kept));
    }

    type Received = Arc<Mutex<Vec<(String, String, serde_json::Value)>>>;

    /// Answers every request with `{"id": 42}` and records method, path and body.
    async fn capture_server() -> (String, Received) {
        let received: Received = Arc::new(Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .fallback(
                |axum::extract::State(received): axum::extract::State<Received>,
                 method: axum::http::Method,
                 uri: axum::http::Uri,
                 axum::Json(body): axum::Json<serde_json::Value>| async move {
                    received.lock().unwrap().push((
                        method.to_string(),
                        uri.path().to_string(),
                        body,
                    ));
                    axum::Json(serde_json::json!({ "id": 42 }))
                },
            )
            .with_state(received.clone());
        let port = crate::store::test_db::serve(app).await;
        (format!("http://127.0.0.1:{port}"), received)
    }

    async fn seeded_pool(provider: &str, host_url: &str) -> SqlitePool {
        let pool = crate::store::test_db::pool().await;
        let auth_mode = if provider == "github" {
            "github_app"
        } else {
            "personal_token"
        };
        for statement in [
            "INSERT INTO users (id, email, oidc_subject, created_at, updated_at) \
             VALUES ('u1', 'dev@example.com', 'sub', 0, 0)"
                .to_string(),
            format!(
                "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
                 VALUES ('i1', '{provider}', '{host_url}', '{auth_mode}', 'u1', 0, 0)"
            ),
            "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
             VALUES ('inst1', 'i1', '99', 'acme', 0, 0)"
                .to_string(),
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
             VALUES ('r1', 'inst1', '7', 'acme/app', 0, 0)"
                .to_string(),
            "INSERT INTO projects (id, name, repository_id, created_by, created_at, updated_at) \
             VALUES ('p1', 'App', 'r1', 'u1', 0, 0)"
                .to_string(),
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'Release', 0, 0)"
                .to_string(),
            "INSERT INTO external_access_network_settings (id, public_url, allowed_origins_json, created_at, updated_at) \
             VALUES (1, 'https://api.oore.example.com', '[\"http://localhost:3000\",\"https://oore.example.com\"]', 0, 0) \
             ON CONFLICT (id) DO UPDATE SET public_url = excluded.public_url, \
                 allowed_origins_json = excluded.allowed_origins_json"
                .to_string(),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    async fn insert_build(pool: &SqlitePool, id: &str, number: i64, created_at: i64) {
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
                 commit_sha, branch, config_snapshot, queued_at, created_at, updated_at) \
             VALUES (?1, 'p1', 'pl1', ?2, 'queued', 'webhook', 'abc123', 'main', \
                 '{\"ui_execution_config\":{\"platforms\":[\"android\",\"ios\"]}}', ?3, ?3, ?3)",
        )
        .bind(id)
        .bind(number)
        .bind(created_at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn set_commit(pool: &SqlitePool, id: &str, sha: &str) {
        sqlx::query("UPDATE builds SET commit_sha = ?2 WHERE id = ?1")
            .bind(id)
            .bind(sha)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn set_status(pool: &SqlitePool, id: &str, status: &str) {
        sqlx::query(
            "UPDATE builds SET status = ?2, started_at = 10, finished_at = 20 WHERE id = ?1",
        )
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn reported_status(pool: &SqlitePool) -> Option<String> {
        pool.scalar("SELECT scm_reported_status FROM builds WHERE id = 'b1'")
            .await
    }

    async fn report_github_build(pool: &SqlitePool, base: &str, build_id: &str) {
        let ctx = load_context(pool, build_id).await.unwrap().unwrap();
        let url = frontend_base_url(pool).await;
        let artifacts = load_artifacts(pool, url.as_ref(), build_id).await.unwrap();
        let sizes = load_size_report(pool, build_id).await.unwrap();
        let analysis = load_analysis_report(pool, build_id).await.unwrap();
        let reports = platform_reports(
            &ctx,
            url.as_ref(),
            &artifacts,
            sizes.as_ref(),
            analysis.as_ref(),
        );
        let client = scm_http_client().unwrap();
        report_github(pool, client, base, "token", &ctx, &reports)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn github_reports_one_check_per_platform_and_rerun_reuses_it() {
        let (base, received) = capture_server().await;
        let pool = seeded_pool("github", "https://github.com").await;
        insert_build(&pool, "b1", 1, 100).await;

        report_github_build(&pool, &base, "b1").await;
        {
            let calls = received.lock().unwrap();
            assert_eq!(calls.len(), 2);
            for (method, path, body) in calls.iter() {
                assert_eq!(method, "POST");
                assert_eq!(path, "/repos/acme/app/check-runs");
                assert_eq!(body["status"], "queued");
                assert_eq!(body["head_sha"], "abc123");
            }
            assert_eq!(calls[0].2["name"], "Release (Android)");
            assert_eq!(calls[1].2["name"], "Release (iOS)");
        }

        pool.exec(
            "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, created_at) \
             VALUES ('a1', 'b1', 'app-release.apk', 'apk', 'k', 0)",
        )
        .await;
        set_status(&pool, "b1", "succeeded").await;
        report_github_build(&pool, &base, "b1").await;
        {
            let calls = received.lock().unwrap();
            let (method, path, android) = &calls[2];
            assert_eq!(method, "PATCH");
            assert_eq!(path, "/repos/acme/app/check-runs/42");
            assert!(android.get("head_sha").is_none());
            assert_eq!(android["conclusion"], "success");
            assert_eq!(
                android["details_url"],
                "https://oore.example.com/builds/b1?install=a1"
            );
            let summary = android["output"]["summary"].as_str().unwrap();
            assert!(summary.contains("app-release.apk"), "{summary}");
            let ios = &calls[3].2;
            assert_eq!(ios["details_url"], "https://oore.example.com/builds/b1");
            assert!(!ios["output"]["summary"].as_str().unwrap().contains("apk"));
        }

        // A rerun of the same commit takes over the existing checks.
        insert_build(&pool, "b2", 2, 200).await;
        report_github_build(&pool, &base, "b2").await;
        // The older build finishing late must not overwrite the rerun.
        report_github_build(&pool, &base, "b1").await;
        let calls = received.lock().unwrap();
        assert_eq!(calls.len(), 6);
        assert_eq!(calls[4].0, "PATCH");
        assert_eq!(calls[4].1, "/repos/acme/app/check-runs/42");
        assert_eq!(calls[4].2["status"], "queued");
        assert_eq!(calls[4].2["external_id"], "b2");
    }

    fn step(name: &str, status: &str, duration_secs: i64) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "status": status,
            "exit_code": if status == "failed" { 1 } else { 0 },
            "started_at": 10,
            "finished_at": 10 + duration_secs,
            "duration_ms": duration_secs * 1000,
        })
    }

    /// Finishes a build with the runner's step results and, for a pipeline
    /// that picks one, its v2 workflow in the snapshot.
    async fn finish_with_steps(
        pool: &SqlitePool,
        id: &str,
        status: &str,
        workflow: Option<&str>,
        steps: &[serde_json::Value],
    ) {
        let mut snapshot =
            serde_json::json!({ "ui_execution_config": { "platforms": ["android", "ios"] } });
        if let Some(workflow) = workflow {
            snapshot["workflow"] = workflow.into();
        }
        sqlx::query("UPDATE builds SET config_snapshot = ?2, step_results = ?3 WHERE id = ?1")
            .bind(id)
            .bind(snapshot.to_string())
            .bind(serde_json::Value::from(steps.to_vec()).to_string())
            .execute(pool)
            .await
            .unwrap();
        set_status(pool, id, status).await;
    }

    #[tokio::test]
    async fn github_v2_check_lists_named_steps_and_the_failed_one() {
        let (base, received) = capture_server().await;
        let pool = seeded_pool("github", "https://github.com").await;
        insert_build(&pool, "b1", 1, 100).await;
        finish_with_steps(
            &pool,
            "b1",
            "failed",
            Some("release"),
            &[
                step("checkout", "succeeded", 3),
                step("Get packages", "succeeded", 0),
                step("Run tests", "failed", 65),
            ],
        )
        .await;

        report_github_build(&pool, &base, "b1").await;
        let calls = received.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let android = &calls[0].2;
        // Branch protection requires checks by name, so it never changes.
        assert_eq!(android["name"], "Release (Android)");
        assert_eq!(calls[1].2["name"], "Release (iOS)");
        assert_eq!(android["conclusion"], "failure");
        assert_eq!(android["output"]["title"], "Build #1 failed at Run tests");
        let summary = android["output"]["summary"].as_str().unwrap();
        assert!(
            summary.starts_with("**Build \\#1 failed at Run tests** for `abc123` on `main`.\n"),
            "{summary}"
        );
        assert!(summary.contains("\nWorkflow `release`\n"), "{summary}");
        assert!(
            summary.contains(
                "**Steps**\n\n| Step | Result | Duration |\n| --- | --- | ---: |\n\
                 | checkout | Passed | 3s |\n\
                 | Get packages | Passed | <1s |\n\
                 | **Run tests** | **Failed** | 1m 05s |\n"
            ),
            "{summary}"
        );
        // Every platform's check shows the step the build stopped at.
        let ios = calls[1].2["output"]["summary"].as_str().unwrap();
        assert!(ios.contains("| **Run tests** | **Failed** |"), "{ios}");
    }

    #[tokio::test]
    async fn github_v2_check_without_a_workflow_lists_steps_by_name() {
        let (base, received) = capture_server().await;
        let pool = seeded_pool("github", "https://github.com").await;
        insert_build(&pool, "b1", 1, 100).await;
        finish_with_steps(
            &pool,
            "b1",
            "succeeded",
            None,
            &[
                step("checkout", "succeeded", 2),
                step("Build Android", "succeeded", 312),
                step("Build iOS", "succeeded", 4000),
                step("Upload [symbols]", "succeeded", 5),
            ],
        )
        .await;

        report_github_build(&pool, &base, "b1").await;
        let calls = received.lock().unwrap();
        let android = &calls[0].2;
        assert_eq!(android["name"], "Release (Android)");
        assert_eq!(android["output"]["title"], "Build #1 succeeded");
        let summary = android["output"]["summary"].as_str().unwrap();
        assert!(!summary.contains("Workflow"), "{summary}");
        assert!(
            summary.contains("| Build Android | Passed | 5m 12s |\n"),
            "{summary}"
        );
        assert!(
            summary.contains("| Build iOS | Passed | 1h 06m |\n"),
            "{summary}"
        );
        assert!(
            summary.contains("| Upload \\[symbols\\] | Passed | 5s |\n"),
            "{summary}"
        );
    }

    #[tokio::test]
    async fn github_v1_check_output_is_unchanged() {
        let (base, received) = capture_server().await;
        let pool = seeded_pool("github", "https://github.com").await;
        insert_build(&pool, "b1", 1, 100).await;
        finish_with_steps(
            &pool,
            "b1",
            "failed",
            None,
            &[
                step("checkout", "succeeded", 3),
                step("pre_build-1", "succeeded", 4),
                step("build-1", "failed", 30),
            ],
        )
        .await;

        report_github_build(&pool, &base, "b1").await;
        let calls = received.lock().unwrap();
        let android = &calls[0].2;
        assert_eq!(android["name"], "Release (Android)");
        assert_eq!(android["output"]["title"], "Build #1 failed");
        assert_eq!(
            android["output"]["summary"],
            "**Build \\#1 failed** for `abc123` on `main`.\n\
             \n[View build and logs](https://oore.example.com/builds/b1)\n"
        );
    }

    #[tokio::test]
    async fn gitlab_v2_status_names_the_failed_step_and_keeps_its_name() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        finish_with_steps(
            &pool,
            "b1",
            "failed",
            Some("adhoc"),
            &[
                step("checkout", "succeeded", 1),
                step("Analyze", "failed", 9),
            ],
        )
        .await;

        report_due_builds(&pool, &key, &base).await.unwrap();
        let calls = received.lock().unwrap();
        assert_eq!(calls[0].2["name"], "Oore: Release (Android)");
        assert_eq!(calls[0].2["description"], "Build #1 failed at Analyze");
        assert_eq!(calls[0].2["state"], "failed");
    }

    #[test]
    fn v1_step_names_are_told_from_v2_names() {
        for name in ["pre_build-1", "build-2", "post_build-10"] {
            assert!(numbered_step(name).is_some(), "{name}");
        }
        for name in [
            "build",
            "build-",
            "build-x",
            "Build Android",
            "Run tests",
            "checkout",
        ] {
            assert!(numbered_step(name).is_none(), "{name}");
        }
    }

    #[test]
    fn long_step_names_are_shortened_in_the_title() {
        let name = "x".repeat(100);
        let short = title_step_name(&name);
        assert_eq!(short.chars().count(), MAX_TITLE_STEP_CHARS);
        assert!(short.ends_with('…'));
    }

    #[tokio::test]
    async fn app_bundles_link_to_android_without_an_install_link() {
        let pool = seeded_pool("github", "https://github.com").await;
        insert_build(&pool, "b1", 1, 100).await;
        pool.exec(
            "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, created_at) \
             VALUES ('a1', 'b1', 'app-release.aab', 'aab', 'k1', 0), \
                    ('a2', 'b1', 'app-release.apk', 'apk', 'k2', 0)",
        )
        .await;
        let url = frontend_base_url(&pool).await;
        let artifacts = load_artifacts(&pool, url.as_ref(), "b1").await.unwrap();
        let aab = artifacts
            .iter()
            .find(|a| a.name == "app-release.aab")
            .unwrap();
        assert_eq!(aab.platform, Some("android"));
        assert_eq!(aab.install_url, None);
        let apk = artifacts
            .iter()
            .find(|a| a.name == "app-release.apk")
            .unwrap();
        assert!(apk.install_url.is_some());
    }

    #[tokio::test]
    async fn github_summary_shows_app_size_change_from_the_base_branch() {
        let (base, received) = capture_server().await;
        let pool = seeded_pool("github", "https://github.com").await;
        sized_builds(
            &pool,
            &[
                ("b1", 1, &[("app-release.aab", "generic", 20_000_000)]),
                ("b2", 2, &[("app-release.aab", "generic", 21_258_291)]),
            ],
        )
        .await;

        report_github_build(&pool, &base, "b2").await;
        let calls = received.lock().unwrap();
        let android = calls[0].2["output"]["summary"].as_str().unwrap();
        assert!(
            android.contains(
                "**App size** compared with [build #1](https://oore.example.com/builds/b1) on `main`"
            ),
            "{android}"
        );
        assert!(
            android.contains("| app-release.aab | 20.3 MB | +1.2 MB (+6.3%) |"),
            "{android}"
        );
        // An app bundle belongs to Android only.
        let ios = calls[1].2["output"]["summary"].as_str().unwrap();
        assert!(!ios.contains("App size"), "{ios}");
    }

    async fn gitlab_pool(base: &str, key: &[u8]) -> SqlitePool {
        let pool = seeded_pool("gitlab", base).await;
        sqlx::query(
            "INSERT INTO integration_credentials (id, integration_id, credential_type, encrypted_value, created_at, updated_at) \
             VALUES ('c1', 'i1', 'access_token', ?1, 0, 0)",
        )
        .bind(crate::crypto::encrypt("glpat-test", key).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    fn gitlab_states(received: &Received) -> Vec<(String, String)> {
        received
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, body)| {
                (
                    body["description"].as_str().unwrap().to_string(),
                    body["state"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn gitlab_statuses_follow_build_transitions() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;

        report_due_builds(&pool, &key, &base).await.unwrap();
        // Scheduled still reads as pending, so nothing new is posted.
        set_status(&pool, "b1", "scheduled").await;
        report_due_builds(&pool, &key, &base).await.unwrap();
        set_status(&pool, "b1", "failed").await;
        report_due_builds(&pool, &key, &base).await.unwrap();

        let calls = received.lock().unwrap().clone();
        let states: Vec<(&str, &str)> = calls
            .iter()
            .map(|(_, _, body)| {
                (
                    body["name"].as_str().unwrap(),
                    body["state"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            states,
            [
                ("Oore: Release (Android)", "pending"),
                ("Oore: Release (iOS)", "pending"),
                ("Oore: Release (Android)", "failed"),
                ("Oore: Release (iOS)", "failed"),
            ]
        );
        assert_eq!(calls[0].1, "/api/v4/projects/7/statuses/abc123");
        assert_eq!(calls[0].2["ref"], "main");
        assert_eq!(
            calls[2].2["target_url"],
            "https://oore.example.com/builds/b1"
        );

        assert_eq!(reported_status(&pool).await.as_deref(), Some("failed"));
    }

    /// Leaves iOS out of a queued build, as `settle_waiting_builds` does.
    async fn leave_ios_out(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "UPDATE builds SET config_snapshot = json_set(config_snapshot, \
                 '$.selected_platforms', json('[\"android\"]'), \
                 '$.left_out_platforms', json('[\"ios\"]'), \
                 '$.platform_note', 'Android only: iOS needs a Mac runner') WHERE id = ?1",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_check_of_a_platform_left_out_later_ends_as_canceled() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        report_due_builds(&pool, &key, &base).await.unwrap();
        leave_ios_out(&pool, "b1").await;
        set_status(&pool, "b1", "succeeded").await;
        report_due_builds(&pool, &key, &base).await.unwrap();

        // A build that never posted a check for iOS says nothing about it:
        // another one may have built it.
        insert_build(&pool, "b2", 2, 200).await;
        leave_ios_out(&pool, "b2").await;
        set_status(&pool, "b2", "succeeded").await;
        report_due_builds(&pool, &key, &base).await.unwrap();

        let posts: Vec<(String, String)> = received
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, body)| {
                (
                    body["name"].as_str().unwrap().to_string(),
                    body["state"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let post = |name: &str, state: &str| (format!("Oore: Release ({name})"), state.to_string());
        assert_eq!(
            posts,
            [
                post("Android", "pending"),
                post("iOS", "pending"),
                post("Android", "success"),
                post("iOS", "canceled"),
                post("Android", "success"),
            ]
        );

        // On GitHub a skipped check would count as passed.
        let mut ctx = load_context(&pool, "b1").await.unwrap().unwrap();
        ctx.status = BuildStatus::Running;
        let reports = left_out_reports(&pool, &ctx, None).await.unwrap();
        let run = github_check_run(&ctx, &reports[0]);
        assert_eq!(run["name"], "Release (iOS)");
        assert_eq!(run["status"], "completed");
        assert_eq!(run["conclusion"], "cancelled");
    }

    #[tokio::test]
    async fn a_failed_size_lookup_still_reports_the_result() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        set_status(&pool, "b1", "succeeded").await;
        pool.exec("DROP TABLE build_artifact_sizes").await;

        report_due_builds(&pool, &key, &base).await.unwrap();

        let states = gitlab_states(&received);
        let succeeded = ("Build #1 succeeded".to_string(), "success".to_string());
        assert_eq!(states, [succeeded.clone(), succeeded]);
    }

    #[tokio::test]
    async fn retention_expiring_a_reported_build_leaves_its_result_alone() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        set_status(&pool, "b1", "succeeded").await;
        report_due_builds(&pool, &key, &base).await.unwrap();
        assert_eq!(received.lock().unwrap().len(), 2);

        set_status(&pool, "b1", "expired").await;
        report_due_builds(&pool, &key, &base).await.unwrap();

        assert_eq!(received.lock().unwrap().len(), 2);
        assert_eq!(reported_status(&pool).await.as_deref(), Some("expired"));
    }

    #[tokio::test]
    async fn gitlab_older_build_finishing_late_does_not_overwrite_a_rerun() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        report_due_builds(&pool, &key, &base).await.unwrap();
        insert_build(&pool, "b2", 2, 200).await;
        set_status(&pool, "b2", "succeeded").await;
        report_due_builds(&pool, &key, &base).await.unwrap();
        set_status(&pool, "b1", "failed").await;
        report_due_builds(&pool, &key, &base).await.unwrap();

        let succeeded = ("Build #2 succeeded".to_string(), "success".to_string());
        let states = gitlab_states(&received);
        assert_eq!(states.len(), 4, "{states:?}");
        assert_eq!(states[2..], [succeeded.clone(), succeeded]);
        assert_eq!(reported_status(&pool).await.as_deref(), Some("failed"));
    }

    /// Answers every request with the status in `status` and counts them.
    async fn faulty_server(
        status: Arc<std::sync::atomic::AtomicU16>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering::SeqCst;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let app = axum::Router::new().fallback(move || async move {
            counted.fetch_add(1, SeqCst);
            let status = axum::http::StatusCode::from_u16(status.load(SeqCst)).unwrap();
            (status, axum::Json(serde_json::json!({ "id": 42 })))
        });
        let base = format!(
            "http://127.0.0.1:{}",
            crate::store::test_db::serve(app).await
        );
        (base, calls)
    }

    /// Records method, path and body, and answers with `answer`'s status and
    /// body for them.
    async fn answering_server(
        answer: fn(&str, &str) -> (u16, serde_json::Value),
    ) -> (String, Received) {
        let received = Received::default();
        let calls = received.clone();
        let app = axum::Router::new().fallback(
            move |method: axum::http::Method, uri: axum::http::Uri, body: axum::body::Bytes| async move {
                let (status, reply) = answer(method.as_str(), uri.path());
                calls.lock().unwrap().push((
                    method.to_string(),
                    uri.path().to_string(),
                    serde_json::from_slice(&body).unwrap_or_default(),
                ));
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    axum::Json(reply),
                )
            },
        );
        let base = format!(
            "http://127.0.0.1:{}",
            crate::store::test_db::serve(app).await
        );
        (base, received)
    }

    /// A server that takes connections and never answers.
    async fn silent_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((connection, _)) = listener.accept().await {
                open.push(connection);
            }
        });
        base
    }

    fn being_reported(reporter: &Reporter) -> Vec<&str> {
        let mut ids: Vec<_> = reporter.reporting.values().map(|b| b.id.as_str()).collect();
        ids.sort_unstable();
        ids
    }

    /// Waits for one report to end and starts what may follow it.
    async fn finish_one(reporter: &mut Reporter) {
        let done = reporter.running.join_next_with_id().await.unwrap();
        reporter.finish(done);
        reporter.start_reports();
    }

    #[tokio::test]
    async fn a_source_that_does_not_answer_holds_up_only_its_own_builds() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&silent_server().await, &key).await;
        for statement in [
            format!(
                "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
                 VALUES ('i2', 'gitlab', '{base}', 'personal_token', 'u1', 0, 0)"
            ),
            "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
             VALUES ('inst2', 'i2', '98', 'other', 0, 0)"
                .to_string(),
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
             VALUES ('r2', 'inst2', '8', 'other/app', 0, 0)"
                .to_string(),
            "INSERT INTO projects (id, name, repository_id, created_by, created_at, updated_at) \
             VALUES ('p2', 'Other', 'r2', 'u1', 0, 0)"
                .to_string(),
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl2', 'p2', 'Release', 0, 0)"
                .to_string(),
            "INSERT INTO integration_credentials (id, integration_id, credential_type, encrypted_value, created_at, updated_at) \
             SELECT 'c2', 'i2', credential_type, encrypted_value, 0, 0 FROM integration_credentials WHERE id = 'c1'"
                .to_string(),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&pool)
                .await
                .unwrap();
        }
        for number in 1..=7 {
            let id = format!("b{number}");
            insert_build(&pool, &id, number, number).await;
            set_commit(&pool, &id, &id).await;
        }
        insert_build(&pool, "other", 8, 100).await;
        pool.exec("UPDATE builds SET project_id = 'p2', pipeline_id = 'pl2' WHERE id = 'other'")
            .await;

        let mut reporter = Reporter::new(pool.clone(), &key, &base);
        reporter.load_due().await.unwrap();
        reporter.start_reports();
        let hung = ["b1", "b2", "b3", "b4", "b5"];
        assert_eq!(being_reported(&reporter), [&hung[..], &["other"]].concat());

        finish_one(&mut reporter).await;
        assert_eq!(received.lock().unwrap().len(), 2);
        assert_eq!(being_reported(&reporter), hung);

        // Builds being reported are not picked up a second time, and a new
        // one of the healthy source goes out.
        set_status(&pool, "other", "succeeded").await;
        reporter.load_due().await.unwrap();
        reporter.start_reports();
        assert_eq!(being_reported(&reporter), [&hung[..], &["other"]].concat());
        finish_one(&mut reporter).await;
        assert_eq!(received.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn builds_of_one_commit_report_one_after_the_other() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        // Made in the same second, and the older one ends last.
        for (id, number) in [("newer", 3), ("older", 2)] {
            insert_build(&pool, id, number, 100).await;
        }
        insert_build(&pool, "apart", 4, 100).await;
        set_commit(&pool, "apart", "def456").await;

        let mut reporter = Reporter::new(pool.clone(), &key, &base);
        reporter.load_due().await.unwrap();
        reporter.start_reports();
        assert_eq!(being_reported(&reporter), ["apart", "older"]);
        // The state it is in when its turn comes is the one reported.
        set_status(&pool, "newer", "succeeded").await;
        finish_one(&mut reporter).await;
        finish_one(&mut reporter).await;
        finish_one(&mut reporter).await;
        assert!(reporter.reporting.is_empty());
        set_status(&pool, "older", "failed").await;
        report_due_builds(&pool, &key, &base).await.unwrap();

        let states: Vec<_> = gitlab_states(&received)
            .into_iter()
            .filter(|(title, _)| !title.contains("#4"))
            .map(|(title, _)| title)
            .collect();
        assert_eq!(
            states,
            [
                "Build #2 is queued",
                "Build #2 is queued",
                "Build #3 succeeded",
                "Build #3 succeeded",
            ]
        );
    }

    /// Makes builds of pull request 5, each of its own commit.
    async fn pull_request_builds(pool: &SqlitePool, ids: &[&str]) {
        pool.exec("INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES ('w1', 'i1', 'd1', 'pull_request', '{\"number\":5}', 0)").await;
        for (number, id) in ids.iter().enumerate() {
            let number = number as i64 + 1;
            insert_build(pool, id, number, number).await;
            set_commit(pool, id, id).await;
            sqlx::query(
                "UPDATE builds SET webhook_id = 'w1', trigger_event = 'pull_request' WHERE id = ?1",
            )
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn builds_of_one_pull_request_report_one_after_the_other() {
        let pool = seeded_pool("github", "https://github.com").await;
        pull_request_builds(&pool, &["b1", "b2", "b3"]).await;
        // b4 shares b2's commit only, and still waits behind it.
        insert_build(&pool, "b4", 4, 4).await;
        set_commit(&pool, "b4", "b2").await;

        let mut reporter = Reporter::new(pool.clone(), &[7u8; 32], "http://127.0.0.1:9");
        reporter.load_due().await.unwrap();
        for turn in ["b1", "b2"] {
            reporter.start_reports();
            assert_eq!(being_reported(&reporter), [turn]);
            let done = reporter.running.join_next_with_id().await.unwrap();
            reporter.finish(done);
        }
        reporter.start_reports();
        assert_eq!(being_reported(&reporter), ["b3", "b4"]);
    }

    #[tokio::test]
    async fn a_rate_limit_pauses_the_source_and_loses_no_report() {
        use std::sync::atomic::Ordering::SeqCst;
        let status = Arc::new(std::sync::atomic::AtomicU16::new(429));
        let (base, calls) = faulty_server(status.clone()).await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        for number in 1..=7 {
            let id = format!("b{number}");
            insert_build(&pool, &id, number, number).await;
            set_commit(&pool, &id, &id).await;
        }

        let mut reporter = Reporter::new(pool.clone(), &key, &base);
        reporter.load_due().await.unwrap();
        reporter.start_reports();
        while !reporter.reporting.is_empty() {
            finish_one(&mut reporter).await;
        }
        assert_eq!(calls.swap(0, SeqCst), REPORTS_PER_SOURCE);
        assert_eq!(reporter.queue.len(), 2);
        let (_, times) = reporter.paused["i1"];
        assert_eq!(times, 1, "limited reports sent together count once");

        // Nothing is counted against the builds, and all go when it ends.
        status.store(201, SeqCst);
        reporter.paused.insert("i1".to_string(), (0, times));
        reporter.load_due().await.unwrap();
        assert_eq!(reporter.queue.len(), 7);
        reporter.start_reports();
        while !reporter.reporting.is_empty() {
            finish_one(&mut reporter).await;
        }
        assert_eq!(calls.load(SeqCst), 14);
        assert!(reporter.paused.is_empty());
        reporter.load_due().await.unwrap();
        assert!(reporter.queue.is_empty());
    }

    /// A build's check and comment, as [`report_build`] sends them.
    async fn try_github_report(pool: &SqlitePool, base: &str, id: &str) -> anyhow::Result<()> {
        let ctx = load_context(pool, id).await?.unwrap();
        let client = scm_http_client().unwrap();
        let reports = platform_reports(&ctx, None, &[], None, None);
        report_github(pool, client, base, "token", &ctx, &reports[..1]).await?;
        report_pr_comment(pool, client, base, "token", &ctx, &[]).await
    }

    #[tokio::test]
    async fn a_github_rate_limit_is_not_a_refusal() {
        let pool = seeded_pool("github", "https://github.com").await;
        insert_build(&pool, "b1", 1, 100).await;
        let (limiting, _) = answering_server(|_, _| {
            let message = "You have exceeded a secondary rate limit";
            (403, serde_json::json!({ "message": message }))
        })
        .await;
        let error = try_github_report(&pool, &limiting, "b1").await.unwrap_err();
        assert!(error.is::<RateLimited>(), "{error}");

        let (refusing, _) = answering_server(|_, _| (403, serde_json::json!({}))).await;
        let error = try_github_report(&pool, &refusing, "b1").await.unwrap_err();
        // Which one it is, is decided by `with_installation_token`.
        assert!(!error.is::<RateLimited>(), "{error}");
    }

    #[tokio::test]
    async fn a_check_and_a_comment_github_made_without_telling_are_found_again() {
        let pool = seeded_pool("github", "https://github.com").await;
        pull_request_builds(&pool, &["b1"]).await;
        set_status(&pool, "b1", "succeeded").await;

        // GitHub makes the check, but the answer never arrives.
        let (losing, _) = answering_server(|_, _| (502, serde_json::json!({}))).await;
        try_github_report(&pool, &losing, "b1").await.unwrap_err();
        // The same for the comment.
        let (losing, _) = answering_server(|_, path| match path {
            "/repos/acme/app/check-runs" => (201, serde_json::json!({ "id": 7 })),
            "/repos/acme/app/commits/b1/check-runs" => {
                // Checks of other builds and pipelines can share the name.
                let runs = serde_json::json!([
                    { "id": 9, "external_id": "other" },
                    { "id": 8, "external_id": null },
                    { "id": 7, "external_id": "b1" },
                ]);
                (200, serde_json::json!({ "check_runs": runs }))
            }
            "/repos/acme/app/check-runs/7" => (200, serde_json::json!({ "id": 7 })),
            _ => (502, serde_json::json!({})),
        })
        .await;
        try_github_report(&pool, &losing, "b1").await.unwrap_err();

        let (github, received) = answering_server(|method, path| match (method, path) {
            ("GET", "/repos/acme/app/issues/5/comments") => (
                200,
                serde_json::json!([
                    { "id": 3, "body": "looks good" },
                    { "id": 4, "body": "<!-- oore-pr-comment:pl1 -->\nolder text" },
                ]),
            ),
            ("PATCH", _) => (200, serde_json::json!({ "id": 4 })),
            _ => (500, serde_json::json!({})),
        })
        .await;
        try_github_report(&pool, &github, "b1").await.unwrap();
        let calls: Vec<_> = received
            .lock()
            .unwrap()
            .iter()
            .map(|(method, path, _)| format!("{method} {path}"))
            .collect();
        assert_eq!(
            calls,
            [
                "PATCH /repos/acme/app/check-runs/7",
                "GET /repos/acme/app/issues/5/comments",
                "PATCH /repos/acme/app/issues/comments/4",
            ]
        );
    }

    #[tokio::test]
    async fn failed_reports_of_one_status_do_not_count_against_the_next() {
        use std::sync::atomic::Ordering::SeqCst;
        let status = Arc::new(std::sync::atomic::AtomicU16::new(500));
        let (base, calls) = faulty_server(status.clone()).await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        let retry_now = async || {
            pool.exec("UPDATE builds SET scm_report_after = NULL").await;
            report_due_builds(&pool, &key, &base).await.unwrap();
        };
        // One try short of giving up on "queued".
        for _ in 1..MAX_REPORT_ATTEMPTS {
            retry_now().await;
        }
        assert_eq!(calls.swap(0, SeqCst), 5);

        // The result is tried at once, not after the wait for "queued".
        set_status(&pool, "b1", "succeeded").await;
        report_due_builds(&pool, &key, &base).await.unwrap();
        assert_eq!(calls.swap(0, SeqCst), 1);

        // Its first failure is not its last.
        status.store(201, SeqCst);
        retry_now().await;
        assert_eq!(calls.load(SeqCst), 2, "one call per platform");
        assert_eq!(reported_status(&pool).await.as_deref(), Some("succeeded"));
    }

    #[tokio::test]
    async fn a_refusal_that_passes_costs_no_status_and_one_that_stays_is_told_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let status = Arc::new(std::sync::atomic::AtomicU16::new(403));
        let (base, calls) = faulty_server(status.clone()).await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        set_status(&pool, "b1", "succeeded").await;
        let try_now = async || {
            pool.exec("UPDATE builds SET scm_report_after = NULL").await;
            report_due_builds(&pool, &key, &base).await.unwrap();
        };
        let warnings = async || -> i64 {
            pool.scalar("SELECT COUNT(*) FROM operator_incidents WHERE status = 'open'")
                .await
        };

        try_now().await;
        assert_eq!(calls.swap(0, SeqCst), 1);
        assert_eq!(warnings().await, 0, "it may pass");
        status.store(201, SeqCst);
        try_now().await;
        assert_eq!(calls.swap(0, SeqCst), 2, "one call per platform");
        assert_eq!(reported_status(&pool).await.as_deref(), Some("succeeded"));

        // This one does not pass: a few tries, then a warning and no more.
        status.store(403, SeqCst);
        set_status(&pool, "b1", "failed").await;
        pool.exec("UPDATE builds SET scm_reported_status = 'running'")
            .await;
        for _ in 0..MAX_REFUSED_ATTEMPTS + 2 {
            try_now().await;
        }
        assert_eq!(calls.swap(0, SeqCst) as i64, MAX_REFUSED_ATTEMPTS);
        assert_eq!(warnings().await, 1);

        // While people know of it, the next build asks once per status.
        insert_build(&pool, "b2", 2, 200).await;
        set_commit(&pool, "b2", "def456").await;
        try_now().await;
        try_now().await;
        assert_eq!(calls.load(SeqCst), 1);
    }

    async fn tries(pool: &SqlitePool, id: &str) -> (i64, Option<i64>) {
        sqlx::query_as("SELECT scm_report_attempts, scm_report_after FROM builds WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_result_outlives_a_long_outage_and_goes_once_the_source_is_back() {
        use std::sync::atomic::Ordering::SeqCst;
        let status = Arc::new(std::sync::atomic::AtomicU16::new(503));
        let (base, calls) = faulty_server(status.clone()).await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        set_status(&pool, "b1", "succeeded").await;

        let mut reporter = Reporter::new(pool.clone(), &key, &base);
        let look = async |reporter: &mut Reporter| {
            reporter.load_due().await.unwrap();
            reporter.start_reports();
            while !reporter.reporting.is_empty() {
                finish_one(reporter).await;
            }
        };
        let mut waited = 0;
        while waited < 23 * 60 * 60 {
            look(&mut reporter).await;
            let (_, after) = tries(&pool, "b1").await;
            let wait = after.expect("the result was given up") - now_unix();
            assert!((4..=MAX_RETRY_SECS).contains(&wait), "{wait}");
            waited += wait;
            pool.exec("UPDATE builds SET scm_report_after = NULL").await;
        }
        look(&mut reporter).await;

        // Another build gets through, and this one does not wait its hour.
        status.store(201, SeqCst);
        insert_build(&pool, "b2", 2, 200).await;
        set_commit(&pool, "b2", "def456").await;
        look(&mut reporter).await;
        assert_ne!(reported_status(&pool).await.as_deref(), Some("succeeded"));
        look(&mut reporter).await;
        assert_eq!(reported_status(&pool).await.as_deref(), Some("succeeded"));
        assert!(calls.load(SeqCst) < 40);
    }

    #[tokio::test]
    async fn an_account_that_works_does_not_hurry_one_that_is_suspended() {
        let key = vec![7u8; 32];
        let pool = gitlab_pool("http://127.0.0.1:9", &key).await;
        let mut reporter = Reporter::new(pool, &key, "");
        for (installation, outcome) in [
            ("suspended", ReportOutcome::SourceDown),
            ("busy", ReportOutcome::Reported { sent: true }),
        ] {
            let task = reporter.running.spawn(async move { outcome });
            let build = DueBuild {
                id: installation.to_string(),
                source: "i1".to_string(),
                installation: installation.to_string(),
                targets: Vec::new(),
            };
            reporter.reporting.insert(task.id(), build);
            finish_one(&mut reporter).await;
        }
        assert!(reporter.recovered.is_empty());
        assert!(reporter.down.contains("suspended"));
    }

    #[tokio::test]
    async fn a_result_waits_for_a_source_whose_credential_ended() {
        use std::sync::atomic::Ordering::SeqCst;
        let status = Arc::new(std::sync::atomic::AtomicU16::new(401));
        let (base, _) = faulty_server(status.clone()).await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        set_status(&pool, "b1", "failed").await;
        for answer in [401, 401, 201] {
            assert_eq!(reported_status(&pool).await, None);
            status.store(answer, SeqCst);
            pool.exec("UPDATE builds SET scm_report_after = NULL").await;
            report_due_builds(&pool, &key, &base).await.unwrap();
        }
        assert_eq!(reported_status(&pool).await.as_deref(), Some("failed"));
    }

    #[tokio::test]
    async fn a_report_the_source_calls_wrong_is_given_up_soon() {
        let status = Arc::new(std::sync::atomic::AtomicU16::new(404));
        let (base, calls) = faulty_server(status).await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        insert_build(&pool, "b1", 1, 100).await;
        for _ in 0..MAX_REPORT_ATTEMPTS + 3 {
            pool.exec("UPDATE builds SET scm_report_after = NULL").await;
            report_due_builds(&pool, &key, &base).await.unwrap();
        }
        let calls = calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(calls as i64, MAX_REPORT_ATTEMPTS);
    }

    #[test]
    fn writes_are_spaced_out_after_a_burst() {
        let pace = WritePace::default();
        let waits: Vec<Duration> = (0..WRITE_BURST + 5).map(|_| pace.next_turn()).collect();
        let (burst, rest) = waits.split_at(WRITE_BURST as usize);
        assert!(burst.iter().all(Duration::is_zero), "{burst:?}");
        for (more, wait) in rest.iter().enumerate() {
            assert_eq!(wait.as_secs_f64().round() as usize, more + 1);
        }
    }

    #[tokio::test]
    async fn finished_builds_are_reported_before_started_ones() {
        let pool = seeded_pool("github", "https://github.com").await;
        for (id, number, status) in [
            ("b1", 1, "queued"),
            ("b2", 2, "running"),
            ("b3", 3, "failed"),
        ] {
            insert_build(&pool, id, number, number).await;
            set_commit(&pool, id, id).await;
            set_status(&pool, id, status).await;
        }
        let mut reporter = Reporter::new(pool, &[7u8; 32], "http://127.0.0.1:9");
        reporter.load_due().await.unwrap();
        let queue: Vec<_> = reporter.queue.iter().map(|build| &build.id[..]).collect();
        assert_eq!(queue, ["b3", "b1", "b2"]);
    }

    const MB: i64 = 1024 * 1024;

    /// An artifact's name, type and size in bytes.
    type SizedArtifact<'a> = (&'a str, &'a str, i64);

    /// Finished, successful builds on `main` with their artifacts' sizes, as
    /// `(build, number, artifacts)`.
    async fn sized_builds(pool: &SqlitePool, builds: &[(&str, i64, &[SizedArtifact<'_>])]) {
        pool.exec("UPDATE projects SET default_branch = 'main'")
            .await;
        for (build, number, artifacts) in builds {
            insert_build(pool, build, *number, number * 100).await;
            set_commit(pool, build, &format!("sha-{build}")).await;
            set_status(pool, build, "succeeded").await;
            for (name, artifact_type, bytes) in *artifacts {
                let artifact_id = format!("{build}-{name}");
                sqlx::query(
                    "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, file_size, created_at) \
                     VALUES (?1, ?2, ?3, ?4, 'k', ?5, 0)",
                )
                .bind(&artifact_id)
                .bind(build)
                .bind(name)
                .bind(artifact_type)
                .bind(bytes)
                .execute(pool)
                .await
                .unwrap();
                crate::artifact_sizes::record_artifact_size(pool, &artifact_id).await;
            }
        }
    }

    async fn set_budget(pool: &SqlitePool, budget: serde_json::Value) {
        sqlx::query("UPDATE pipelines SET size_budget = ?1 WHERE id = 'pl1'")
            .bind(budget.to_string())
            .execute(pool)
            .await
            .unwrap();
    }

    /// An app bundle that grew by 1.2 MB (+6.3%) from build #1 to #2.
    async fn grown_bundle(pool: &SqlitePool) {
        sized_builds(
            pool,
            &[
                ("b1", 1, &[("app-release.aab", "aab", 20_000_000)]),
                ("b2", 2, &[("app-release.aab", "aab", 21_258_291)]),
            ],
        )
        .await;
    }

    /// The Android and iOS check runs reported for build #2.
    async fn report_checks(pool: &SqlitePool) -> (serde_json::Value, serde_json::Value) {
        let (base, received) = capture_server().await;
        report_github_build(pool, &base, "b2").await;
        let calls = received.lock().unwrap();
        assert_eq!(calls.len(), 2);
        (calls[0].2.clone(), calls[1].2.clone())
    }

    fn summary(check: &serde_json::Value) -> &str {
        check["output"]["summary"].as_str().unwrap()
    }

    #[tokio::test]
    async fn a_build_within_its_size_budget_passes_the_check() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [
                { "kind": "aab", "max_bytes": 30 * MB, "max_increase_bytes": 2 * MB, "max_increase_percent": 10 }
            ] }),
        )
        .await;

        let (android, ios) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "success");
        assert_eq!(android["output"]["title"], "Build #2 succeeded");
        assert!(
            summary(&android).contains("**Size budget**: every artifact is within the budget."),
            "{}",
            summary(&android)
        );
        // No rule covers the iOS check's artifacts.
        assert!(!summary(&ios).contains("Size budget"), "{}", summary(&ios));
    }

    #[tokio::test]
    async fn a_failing_size_budget_fails_the_check_with_the_delta() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [
                { "kind": "aab", "max_bytes": 30 * MB, "max_increase_bytes": MB }
            ] }),
        )
        .await;

        let (android, ios) = report_checks(&pool).await;
        // Branch protection requires checks by name, so it never changes.
        assert_eq!(android["name"], "Release (Android)");
        assert_eq!(android["status"], "completed");
        assert_eq!(android["conclusion"], "failure");
        assert_eq!(
            android["output"]["title"],
            "Build #2 succeeded but is over the size budget"
        );
        let text = summary(&android);
        assert!(text.contains("**Size budget exceeded**"), "{text}");
        assert!(
            text.contains("| app-release.aab | Grows at most 1.0 MB | +1.2 MB (+6.3%) |"),
            "{text}"
        );
        // The size limit holds, so only the increase is listed.
        assert!(!text.contains("At most"), "{text}");
        // The app bundle is Android's, so the iOS check still passes.
        assert_eq!(ios["name"], "Release (iOS)");
        assert_eq!(ios["conclusion"], "success");
        // The build itself still succeeded.
        let status: String = pool
            .scalar("SELECT status FROM builds WHERE id = 'b2'")
            .await;
        assert_eq!(status, "succeeded");
    }

    #[tokio::test]
    async fn a_warning_size_budget_keeps_the_check_result() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "warn", "rules": [
                { "kind": "aab", "max_increase_percent": 5 }
            ] }),
        )
        .await;

        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "success");
        assert_eq!(android["output"]["title"], "Build #2 succeeded");
        let text = summary(&android);
        assert!(text.contains("**Size budget warning**"), "{text}");
        assert!(
            text.contains("| app-release.aab | Grows at most 5% | +1.2 MB (+6.29%) |"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn without_a_baseline_only_maximum_sizes_apply() {
        let pool = seeded_pool("github", "https://github.com").await;
        sized_builds(&pool, &[("b2", 2, &[("app-release.aab", "aab", 25 * MB)])]).await;

        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [
                { "kind": "aab", "max_increase_bytes": 0, "max_increase_percent": 0 }
            ] }),
        )
        .await;
        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "success");
        assert!(
            summary(&android).contains(
                "Nothing to compare app-release.aab with, so only the max size was checked."
            ),
            "{}",
            summary(&android)
        );

        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [
                { "kind": "aab", "max_bytes": 20 * MB, "max_increase_bytes": 0 }
            ] }),
        )
        .await;
        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        let text = summary(&android);
        assert!(
            text.contains("| app-release.aab | At most 20.0 MB | 25.0 MB |"),
            "{text}"
        );
        assert!(!text.contains("Grows at most"), "{text}");
    }

    #[tokio::test]
    async fn each_artifact_is_held_to_the_rule_for_its_kind() {
        let pool = seeded_pool("github", "https://github.com").await;
        sized_builds(
            &pool,
            &[
                (
                    "b1",
                    1,
                    &[
                        ("app-release.aab", "aab", 20 * MB),
                        ("app-release.apk", "apk", 30 * MB),
                        ("Runner.ipa", "ipa", 40 * MB),
                    ],
                ),
                (
                    "b2",
                    2,
                    &[
                        ("app-release.aab", "aab", 21 * MB),
                        ("app-release.apk", "apk", 33 * MB),
                        ("Runner.ipa", "ipa", 45 * MB),
                    ],
                ),
            ],
        )
        .await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [
                { "kind": "aab", "max_increase_percent": 10 },
                { "kind": "apk", "max_increase_percent": 5, "max_bytes": 32 * MB },
                { "kind": "ipa", "max_bytes": 44 * MB }
            ] }),
        )
        .await;

        let (android, ios) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        let text = summary(&android);
        assert!(
            text.contains("| app-release.apk | At most 32.0 MB | 33.0 MB |"),
            "{text}"
        );
        assert!(
            text.contains("| app-release.apk | Grows at most 5% | +3.0 MB (+10.00%) |"),
            "{text}"
        );
        assert!(!text.contains("| app-release.aab | Grows"), "{text}");
        assert_eq!(ios["conclusion"], "failure");
        assert!(
            summary(&ios).contains("| Runner.ipa | At most 44.0 MB | 45.0 MB |"),
            "{}",
            summary(&ios)
        );
    }

    #[tokio::test]
    async fn gitlab_statuses_describe_the_size_budget() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        grown_bundle(&pool).await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [{ "kind": "aab", "max_increase_bytes": MB }] }),
        )
        .await;
        pool.exec("UPDATE builds SET scm_reported_status = status WHERE id = 'b1'")
            .await;

        report_due_builds(&pool, &key, &base).await.unwrap();
        assert_eq!(
            gitlab_states(&received),
            [
                (
                    "Build #2 succeeded · over the size budget: app-release.aab +1.2 MB (+6.3%)"
                        .to_string(),
                    "failed".to_string()
                ),
                ("Build #2 succeeded".to_string(), "success".to_string()),
            ]
        );

        // A warning keeps the status and still says so.
        received.lock().unwrap().clear();
        set_budget(
            &pool,
            serde_json::json!({ "mode": "warn", "rules": [{ "kind": "aab", "max_increase_bytes": MB }] }),
        )
        .await;
        pool.exec("UPDATE builds SET scm_reported_status = NULL WHERE id = 'b2'")
            .await;
        report_due_builds(&pool, &key, &base).await.unwrap();
        assert_eq!(
            gitlab_states(&received)[0],
            (
                "Build #2 succeeded · size budget warning: app-release.aab +1.2 MB (+6.3%)"
                    .to_string(),
                "success".to_string()
            )
        );
    }

    #[tokio::test]
    async fn artifacts_of_no_platform_count_against_every_check() {
        let pool = seeded_pool("github", "https://github.com").await;
        sized_builds(
            &pool,
            &[(
                "b2",
                2,
                &[
                    ("symbols.zip", "generic", 50 * MB),
                    // The name tells an untyped APK's platform.
                    ("app-release.apk", "generic", 40 * MB),
                ],
            )],
        )
        .await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [
                { "kind": "zip", "max_bytes": 10 * MB },
                { "kind": "apk", "max_bytes": 10 * MB }
            ] }),
        )
        .await;

        let (android, ios) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        assert_eq!(ios["conclusion"], "failure");
        let android = summary(&android);
        assert!(
            android.contains("| symbols.zip | At most 10.0 MB |"),
            "{android}"
        );
        assert!(
            android.contains("| app-release.apk | At most 10.0 MB |"),
            "{android}"
        );
        let ios = summary(&ios);
        assert!(ios.contains("| symbols.zip | At most 10.0 MB |"), "{ios}");
        assert!(!ios.contains("app-release.apk"), "{ios}");
    }

    #[tokio::test]
    async fn a_rerun_of_the_same_commit_is_not_its_own_baseline() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        // b3 reruns b2's commit on main.
        sized_builds(
            &pool,
            &[("b3", 3, &[("app-release.aab", "aab", 21_258_291)])],
        )
        .await;
        set_commit(&pool, "b3", "sha-b2").await;

        let report = load_size_report(&pool, "b3").await.unwrap().unwrap();
        let baseline = report.baseline.unwrap();
        assert_eq!(baseline.build_id, "b1");
        assert_eq!(report.artifacts[0].delta_bytes, Some(1_258_291));
    }

    #[tokio::test]
    async fn an_unavailable_size_report_leaves_the_check_result_and_says_so() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [{ "kind": "aab", "max_increase_bytes": 0 }] }),
        )
        .await;
        pool.exec("DROP TABLE build_artifact_sizes").await;

        let ctx = load_context(&pool, "b2").await.unwrap().unwrap();
        // The reporter passes no sizes when loading them fails.
        let reports = platform_reports(&ctx, None, &[], None, None);
        let android = github_check_run(&ctx, &reports[0]);
        assert_eq!(android["conclusion"], "success");
        assert_eq!(android["output"]["title"], "Build #2 succeeded");
        assert!(
            summary(&android).contains("**The size budget could not be checked.**"),
            "{}",
            summary(&android)
        );
    }

    #[tokio::test]
    async fn any_growth_from_an_empty_baseline_exceeds_a_percent_limit() {
        let pool = seeded_pool("github", "https://github.com").await;
        sized_builds(
            &pool,
            &[
                ("b1", 1, &[("app-release.aab", "aab", 0)]),
                ("b2", 2, &[("app-release.aab", "aab", 2_048)]),
            ],
        )
        .await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [{ "kind": "aab", "max_increase_percent": 1000 }] }),
        )
        .await;

        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        assert!(
            summary(&android).contains("| app-release.aab | Grows at most 1000% | +2.0 KB |"),
            "{}",
            summary(&android)
        );
    }

    #[tokio::test]
    async fn only_the_split_apk_over_its_budget_is_listed() {
        let pool = seeded_pool("github", "https://github.com").await;
        sized_builds(
            &pool,
            &[
                (
                    "b1",
                    1,
                    &[
                        ("app-arm64-v8a-release.apk", "apk", 20 * MB),
                        ("app-x86_64-release.apk", "apk", 20 * MB),
                    ],
                ),
                (
                    "b2",
                    2,
                    &[
                        ("app-arm64-v8a-release.apk", "apk", 22 * MB),
                        ("app-x86_64-release.apk", "apk", 20 * MB + 512 * 1024),
                    ],
                ),
            ],
        )
        .await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [{ "kind": "apk", "max_increase_bytes": MB }] }),
        )
        .await;

        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        let text = summary(&android);
        assert!(
            text.contains(
                "| app-arm64-v8a-release.apk | Grows at most 1.0 MB | +2.0 MB (+10.0%) |"
            ),
            "{text}"
        );
        assert!(!text.contains("x86\\_64-release.apk | Grows"), "{text}");
    }

    async fn set_file_budgets(pool: &SqlitePool, build_id: &str, budgets: serde_json::Value) {
        sqlx::query(
            "UPDATE builds SET config_snapshot = json_set(config_snapshot, '$.file_size_budgets', json(?2)) WHERE id = ?1",
        )
        .bind(build_id)
        .bind(budgets.to_string())
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_pipeline_budget_is_a_floor_that_file_budgets_add_to() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        // The pipeline's budget fails the bundle; the file's alone would not.
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [{ "kind": "aab", "max_bytes": 1 }] }),
        )
        .await;
        set_file_budgets(
            &pool,
            "b2",
            serde_json::json!([{
                "platform": "android",
                "source": "workflows.release.targets.android.budgets",
                "budget": { "mode": "fail", "rules": [{ "kind": "aab", "max_increase_bytes": 2 * MB }] },
            }]),
        )
        .await;

        let (android, ios) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        let text = summary(&android);
        assert!(text.contains("**Size budget exceeded**"), "{text}");
        assert!(
            text.contains(
                "Checked against the pipeline's size budget and `workflows.release.targets.android.budgets` in the build's `.oore.yaml`."
            ),
            "{text}"
        );
        assert!(
            text.contains("| Artifact | Limit | Actual | Budget |"),
            "{text}"
        );
        assert!(text.contains(" | Pipeline |"), "{text}");
        assert!(!text.contains("| `workflows.release"), "{text}");
        // No budget covers the iOS check's artifacts.
        assert_eq!(ios["conclusion"], "success");
        assert!(!summary(&ios).contains("Size budget"), "{}", summary(&ios));

        // With no pipeline budget, the file's budget alone applies.
        set_file_budgets(
            &pool,
            "b2",
            serde_json::json!([{
                "platform": "android",
                "source": "targets.android.budgets",
                "budget": { "mode": "fail", "rules": [{ "kind": "aab", "max_increase_percent": 5 }] },
            }]),
        )
        .await;
        set_budget(&pool, serde_json::json!({})).await;
        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        let text = summary(&android);
        assert!(
            text.contains(
                "| app-release.aab | Grows at most 5% | +1.2 MB (+6.29%) | `targets.android.budgets` |"
            ),
            "{text}"
        );
        assert!(
            text.contains("Set by `targets.android.budgets` in the build's `.oore.yaml`."),
            "{text}"
        );

        // The strictest mode among the broken budgets decides: a warning
        // pipeline budget does not soften a failing file budget.
        set_budget(
            &pool,
            serde_json::json!({ "mode": "warn", "rules": [{ "kind": "aab", "max_bytes": 1 }] }),
        )
        .await;
        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        let text = summary(&android);
        assert!(text.contains(" | Pipeline (warns only) |"), "{text}");
        assert!(text.contains(" | `targets.android.budgets` |"), "{text}");

        // A file budget the bundle is within leaves the pipeline's warning.
        set_file_budgets(
            &pool,
            "b2",
            serde_json::json!([{
                "platform": "android",
                "source": "targets.android.budgets",
                "budget": { "mode": "fail", "rules": [{ "kind": "aab", "max_increase_percent": 50 }] },
            }]),
        )
        .await;
        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "success");
        assert!(
            summary(&android).contains("**Size budget warning**"),
            "{}",
            summary(&android)
        );
    }

    #[tokio::test]
    async fn a_file_budget_on_another_target_keeps_the_pipeline_budget() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        set_budget(
            &pool,
            serde_json::json!({ "mode": "fail", "rules": [{ "kind": "aab", "max_bytes": 1 }] }),
        )
        .await;
        set_file_budgets(
            &pool,
            "b2",
            serde_json::json!([{
                "platform": "ios",
                "source": "targets.ios.budgets",
                "budget": { "mode": "fail", "rules": [{ "kind": "ipa", "max_bytes": 1 }] },
            }]),
        )
        .await;
        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        let text = summary(&android);
        assert!(text.contains("**Size budget exceeded**"), "{text}");
        assert!(!text.contains("targets.ios.budgets"), "{text}");
        assert!(text.contains("| Artifact | Limit | Actual |\n"), "{text}");
    }

    async fn analyze(pool: &SqlitePool, build_id: &str, errors: i64, warnings: i64, infos: i64) {
        use oore_contract::{AnalyzerDiagnostic, RunnerAnalyzerReport};
        let mut diagnostics = Vec::new();
        if errors > 0 {
            diagnostics.push(AnalyzerDiagnostic {
                severity: AnalyzerSeverity::Error,
                code: "undefined_identifier".to_string(),
                message: "Undefined name 'sessoin'.".to_string(),
                file: "lib/src/login.dart".to_string(),
                line: 42,
                column: 5,
            });
        }
        for index in 0..warnings {
            diagnostics.push(AnalyzerDiagnostic {
                severity: AnalyzerSeverity::Warning,
                code: "unused_import".to_string(),
                message: "Unused import: 'dart:async'.".to_string(),
                file: format!("lib/w{index}.dart"),
                line: 3,
                column: 8,
            });
        }
        crate::build_analysis::record_analysis(
            pool,
            build_id,
            &RunnerAnalyzerReport {
                counts: AnalyzerCounts {
                    errors,
                    warnings,
                    infos,
                },
                diagnostics,
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_check_shows_analyzer_counts_and_the_change_from_the_base_branch() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        analyze(&pool, "b1", 0, 1, 4).await;
        analyze(&pool, "b2", 1, 3, 4).await;

        let (android, ios) = report_checks(&pool).await;
        let text = summary(&android);
        assert!(
            text.contains(
                "**Analyzer** compared with [build #1](https://oore.example.com/builds/b1) on `main`"
            ),
            "{text}"
        );
        for row in [
            "| Errors | 1 | +1 |",
            "| Warnings | 3 | +2 |",
            "| Infos | 4 | 0 |",
        ] {
            assert!(text.contains(row), "{row}\n{text}");
        }
        assert!(
            text.contains(
                "- Error `lib/src/login.dart:42` Undefined name 'sessoin'. (`undefined_identifier`)"
            ),
            "{text}"
        );
        assert!(
            text.contains("4 more diagnostics are not shown. Run `dart analyze` on the commit to see them all."),
            "{text}"
        );
        // The analysis covers the whole app, so every check shows it.
        assert!(summary(&ios).contains("**Analyzer**"), "{}", summary(&ios));
        // It never changes the result.
        assert_eq!(android["conclusion"], "success");

        // A failed build shows its analysis too.
        set_status(&pool, "b2", "failed").await;
        let (android, _) = report_checks(&pool).await;
        assert_eq!(android["conclusion"], "failure");
        assert!(summary(&android).contains("| Warnings | 3 | +2 |"));
    }

    #[tokio::test]
    async fn without_an_analyzed_baseline_the_counts_have_no_change() {
        let pool = seeded_pool("github", "https://github.com").await;
        grown_bundle(&pool).await;
        analyze(&pool, "b2", 0, 1, 0).await;
        let (android, _) = report_checks(&pool).await;
        let text = summary(&android);
        assert!(
            text.contains(
                "No earlier successful build on `main` reported an analysis to compare with."
            ),
            "{text}"
        );
        assert!(text.contains("| Warnings | 1 | — |"), "{text}");

        // A build without an analysis has no section.
        pool.exec("DELETE FROM build_analyses").await;
        let (android, _) = report_checks(&pool).await;
        assert!(
            !summary(&android).contains("Analyzer"),
            "{}",
            summary(&android)
        );
    }

    #[tokio::test]
    async fn gitlab_statuses_describe_the_analysis() {
        let (base, received) = capture_server().await;
        let key = vec![7u8; 32];
        let pool = gitlab_pool(&base, &key).await;
        grown_bundle(&pool).await;
        analyze(&pool, "b1", 0, 1, 4).await;
        analyze(&pool, "b2", 1, 3, 0).await;
        pool.exec("UPDATE builds SET scm_reported_status = status WHERE id = 'b1'")
            .await;

        report_due_builds(&pool, &key, &base).await.unwrap();
        assert_eq!(
            gitlab_states(&received)[0],
            (
                "Build #2 succeeded · analyzer: 1 error (+1), 3 warnings (+2)".to_string(),
                "success".to_string()
            )
        );
    }

    #[test]
    fn count_changes_read_as_signed_numbers() {
        assert_eq!(count_delta(3, Some(1)).as_deref(), Some("+2"));
        assert_eq!(count_delta(1, Some(3)).as_deref(), Some("−2"));
        assert_eq!(count_delta(2, Some(2)).as_deref(), Some("0"));
        assert_eq!(count_delta(2, None), None);
    }
}
