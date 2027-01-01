use oore_contract::{
    BuildDetailResponse, BuildDiagnosis, BuildDiagnosisStep, BuildDiagnosisTest, BuildFailureHint,
    BuildFailureHintResponse, BuildTestResultsResponse, InstancePreferencesResponse,
    ListBuildsResponse, ListRunnersResponse, PipelineDetailResponse,
};
use schemars::JsonSchema;
use serde::Deserialize;

use super::{calls_to_find_a_build, is_failure, is_finished, is_held, resolve};
use crate::api::{Api, OpError, Request};
use crate::args::{Bounded, Id};
use crate::logs::{LogFilter, fetch_chunks, log_lines};
use crate::{Command, Cx, Effect, Meta, Op};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiagnoseBuild {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Lines of the failed step to show.
    #[arg(long, default_value_t)]
    #[serde(default)]
    pub tail: Bounded<1, 200, 40>,
}

impl Op for DiagnoseBuild {
    const META: Meta = Meta {
        tool: "diagnose_build",
        command: Command::Is("build why"),
        title: "Explain a failed or waiting build",
        about: "Explain why a build failed: the step, the likely cause and fix, the failed tests \
                and the last lines of the log. For a queued build, what it waits for.",
        for_agents: "Start here for any failed or stuck build.",
        calls: calls_to_find_a_build![
            "get_build_diagnosis",
            // What a queued build waits for.
            "list_runners",
            "get_instance_preferences",
            "get_pipeline",
            "list_builds",
            // For a daemon without the one above.
            "get_build",
            "get_build_failure_hint",
            "get_build_test_results",
            "get_build_logs",
        ],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = BuildDiagnosis;
    type View = BuildDiagnosis;

    async fn run(&self, cx: &Cx<'_>) -> Result<BuildDiagnosis, OpError> {
        let build_id = &resolve(cx, &self.build_id).await?;
        let request = Request::get(&["v1", "builds", build_id, "diagnosis"], "build diagnosis")
            .query("tail", self.tail);
        let mut diagnosis = match cx.api.read_if_supported(request).await? {
            Some(diagnosis) => diagnosis,
            // A missing route or a missing build; the build lookup in here
            // tells which.
            None => diagnose_from_parts(cx.api, build_id, self.tail.get() as usize).await?,
        };
        if diagnosis.status == "queued" {
            diagnosis.hint = what_it_waits_for(cx.api, build_id).await?;
        }
        Ok(diagnosis)
    }

    fn view(&self, out: BuildDiagnosis) -> BuildDiagnosis {
        out
    }

    fn text(&self, out: &BuildDiagnosis) -> String {
        render(out)
    }
}

/// Why no runner took a queued build yet, as far as the caller may see.
async fn what_it_waits_for(
    api: &dyn Api,
    build_id: &str,
) -> Result<Option<BuildFailureHint>, OpError> {
    let hint = |cause: String, fix: Option<String>| {
        Some(BuildFailureHint {
            step: None,
            line: String::new(),
            sequence: 0,
            category: "other".into(),
            cause,
            fix,
        })
    };
    let detail: BuildDetailResponse = api
        .read(Request::get(&["v1", "builds", build_id], "build lookup"))
        .await?;
    if is_held(&detail.build) {
        let fix = "Someone who may approve it does so under Approvals in Oore, or with `oore build approve`.";
        return Ok(hint("It waits for approval.".into(), Some(fix.into())));
    }
    // Not everyone may see this, or the runners.
    let request = Request::get(&["v1", "settings", "preferences"], "settings");
    let settings: Option<InstancePreferencesResponse> = api.read(request).await.ok();
    if settings.is_some_and(|settings| settings.preferences.direct_macos_runner_paused) {
        let fix = "Resume builds under Settings > Runners.";
        return Ok(hint("Builds are paused.".into(), Some(fix.into())));
    }
    let request = Request::get(&["v1", "runners"], "runner list").query("limit", 100);
    let runners: Option<ListRunnersResponse> = api.read(request).await.ok();
    if let Some(runners) = runners {
        if runners.total == 0 {
            let fix = "Settings > Runners > Add runner shows the command for the machine that should build.";
            return Ok(hint("There is no runner yet.".into(), Some(fix.into())));
        }
        if runners.online_total == 0 {
            let fix = "Start one. `oore status` on its machine says what is wrong.";
            return Ok(hint("Every runner is offline.".into(), Some(fix.into())));
        }
        // The labels the scheduler matches, fixed when the build was queued.
        let needs: Vec<String> =
            serde_json::from_value(detail.build.config_snapshot["runs_on"].clone())
                .unwrap_or_default();
        let fits = runners.runners.iter().any(|runner| {
            matches!(runner.status.as_str(), "online" | "busy")
                && needs.iter().all(|label| runner.labels.contains(label))
        });
        if !fits && runners.runners.len() as i64 == runners.total {
            return Ok(hint(
                format!(
                    "No online runner has {} {}.",
                    if needs.len() == 1 { "the label" } else { "all of the labels" },
                    needs.join(", ")
                ),
                Some("Start one that has them, or change `runs_on` of the pipeline and run the build again.".into()),
            ));
        }
    }
    if let Some(limit) = full_pipeline(api, &detail.build.pipeline_id).await {
        let cause = match limit {
            1 => "Its pipeline runs one build at a time, and one is running.".to_string(),
            limit => format!("Its pipeline runs {limit} builds at a time, and that many are."),
        };
        return Ok(hint(cause, None));
    }
    Ok(detail.queue.and_then(|queue| {
        let builds = |count: i64| match count {
            1 => "1 build".to_string(),
            count => format!("{count} builds"),
        };
        let cause = match (queue.ahead, queue.running) {
            (0, 0) => return None,
            (0, running) => format!("{} running now.", builds(running)),
            (ahead, 0) => format!("{} queued before it.", builds(ahead)),
            (ahead, running) => {
                format!(
                    "{} queued before it, and {running} running now.",
                    builds(ahead)
                )
            }
        };
        hint(cause, None)
    }))
}

/// The pipeline's own limit of builds at a time, when it is reached.
async fn full_pipeline(api: &dyn Api, pipeline_id: &str) -> Option<u32> {
    let request = Request::get(&["v1", "pipelines", pipeline_id], "pipeline lookup");
    let detail: PipelineDetailResponse = api.read(request).await.ok()?;
    let limit = detail.pipeline.concurrency.max_concurrent?;
    if limit == 0 {
        return None;
    }
    let mut active = 0;
    for status in ["assigned", "running"] {
        let request = Request::get(&["v1", "builds"], "build list")
            .query("pipeline_id", pipeline_id)
            .query("status", status)
            .query("limit", 1);
        let found: ListBuildsResponse = api.read(request).await.ok()?;
        active += found.total;
    }
    (active >= i64::from(limit)).then_some(limit)
}

/// Builds the diagnosis from the separate calls, for a daemon without
/// `GET /v1/builds/{id}/diagnosis`.
async fn diagnose_from_parts(
    api: &dyn Api,
    build_id: &str,
    tail: usize,
) -> Result<BuildDiagnosis, OpError> {
    let detail: BuildDetailResponse = api
        .read(Request::get(&["v1", "builds", build_id], "build lookup"))
        .await?;
    let build = detail.build;
    let mut diagnosis = BuildDiagnosis {
        build_id: build.id.clone(),
        build_number: build.build_number,
        status: build.status.clone(),
        failed_step: None,
        hint: None,
        log_tail: Vec::new(),
        log_tail_truncated: false,
        failed_tests: Vec::new(),
        failed_tests_total: 0,
        url: None,
    };
    if !is_failure(&build.status) {
        return Ok(diagnosis);
    }
    diagnosis.failed_step = build.step_results.as_ref().and_then(|steps| {
        steps
            .iter()
            .find(|step| step.status == "failed")
            .map(|step| BuildDiagnosisStep {
                name: step.name.clone(),
                label: step.name.clone(),
                exit_code: step.exit_code,
            })
    });
    let hint: Option<BuildFailureHintResponse> = api
        .read_if_supported(Request::get(
            &["v1", "builds", build_id, "failure-hint"],
            "failure hint",
        ))
        .await
        .unwrap_or(None);
    diagnosis.hint = hint.and_then(|response| response.hint);
    let tests: Option<BuildTestResultsResponse> = api
        .read_if_supported(Request::get(
            &["v1", "builds", build_id, "tests"],
            "test results",
        ))
        .await
        .unwrap_or(None);
    if let Some(tests) = tests {
        diagnosis.failed_tests_total = i64::try_from(tests.failures.len()).unwrap_or(0);
        diagnosis.failed_tests = tests
            .failures
            .into_iter()
            .take(20)
            .map(|failure| BuildDiagnosisTest {
                name: if failure.suite.is_empty() {
                    failure.name
                } else {
                    format!("{} {}", failure.suite, failure.name)
                },
                message: failure.message,
            })
            .collect();
    }
    let (chunks, _) = fetch_chunks(api, build_id, None, None).await?;
    let mut current = None;
    let step = diagnosis
        .failed_step
        .as_ref()
        .map(|step| step.name.clone())
        .or_else(|| diagnosis.hint.as_ref().and_then(|hint| hint.step.clone()));
    let lines = log_lines(&chunks, &mut current);
    let has_step = step
        .as_deref()
        .is_some_and(|step| lines.iter().any(|line| line.step.as_deref() == Some(step)));
    let filter = LogFilter {
        step: step.filter(|_| has_step),
        search: None,
        tail: Some(tail),
    };
    let (lines, truncated) = filter.apply(lines);
    diagnosis.log_tail = lines.into_iter().map(|line| line.text).collect();
    diagnosis.log_tail_truncated = truncated;
    Ok(diagnosis)
}

fn render(diagnosis: &BuildDiagnosis) -> String {
    let status = diagnosis.status.replace('_', " ");
    let mut out = format!("Build #{} {status}", diagnosis.build_number);
    if !is_failure(&diagnosis.status) {
        out.push_str(if is_finished(&diagnosis.status) {
            "; it did not fail, so there is nothing to explain.\n"
        } else {
            "; it has not finished.\n"
        });
        if let Some(hint) = (diagnosis.status == "queued")
            .then_some(diagnosis.hint.as_ref())
            .flatten()
        {
            out.push_str(&hint.cause);
            out.push('\n');
            if let Some(fix) = &hint.fix {
                out.push_str(&format!("Fix: {fix}\n"));
            }
        }
        return out;
    }
    match &diagnosis.failed_step {
        Some(step) => {
            out.push_str(&format!(" in step {}", step.label));
            if let Some(code) = step.exit_code {
                out.push_str(&format!(" (exit {code})"));
            }
            out.push('\n');
        }
        None => out.push('\n'),
    }
    if let Some(hint) = &diagnosis.hint {
        out.push_str(&format!("\nCause: {}\n", hint.cause));
        if let Some(fix) = &hint.fix {
            out.push_str(&format!("Fix: {fix}\n"));
        }
        out.push_str(&format!("Line: {}\n", hint.line));
    }
    if !diagnosis.failed_tests.is_empty() {
        out.push_str(&format!(
            "\n{} failed {}:\n",
            diagnosis.failed_tests_total,
            if diagnosis.failed_tests_total == 1 {
                "test"
            } else {
                "tests"
            }
        ));
        for test in &diagnosis.failed_tests {
            match &test.message {
                Some(message) => {
                    let first = message.lines().next().unwrap_or_default();
                    out.push_str(&format!("  {}: {first}\n", test.name));
                }
                None => out.push_str(&format!("  {}\n", test.name)),
            }
        }
    }
    if !diagnosis.log_tail.is_empty() {
        out.push_str(&format!(
            "\nLast {} lines{}:\n",
            diagnosis.log_tail.len(),
            match (diagnosis.log_tail_truncated, &diagnosis.failed_step) {
                (true, Some(_)) => " of the step",
                (true, None) => " of the log",
                (false, _) => "",
            }
        ));
        for line in &diagnosis.log_tail {
            out.push_str(&format!("  {line}\n"));
        }
    }
    if let Some(url) = &diagnosis.url {
        out.push_str(&format!("\n{url}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::BoxFuture;

    /// A queued build, the runners (none when the caller may not see them)
    /// and the labels it asks for.
    struct Queued {
        runners: Option<Value>,
        runs_on: Value,
        paused: bool,
        /// The pipeline's builds at a time; one is running.
        limit: Option<u32>,
    }

    impl Api for Queued {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Value, OpError>> {
            let target = request.target();
            let answer = if target.contains("/runners") {
                self.runners
                    .clone()
                    .ok_or_else(|| OpError::new("insufficient_role", "no"))
            } else if target.contains("/preferences") {
                Ok(json!({"preferences": {
                    "key_storage_mode": "file", "runtime_mode": "local",
                    "remote_auth_mode": "oidc", "direct_macos_runner_paused": self.paused,
                    "restart_required": false,
                }}))
            } else if target.contains("/pipelines/") {
                Ok(json!({"build_count": 2, "pipeline": {
                    "id": "p1", "project_id": "a1", "name": "Release", "enabled": true,
                    "config_path": ".oore.yaml", "trigger_config": {},
                    "concurrency": {"max_concurrent": self.limit},
                    "created_at": 0, "updated_at": 0,
                }}))
            } else if target.contains("status=") {
                let total = i64::from(target.contains("status=running"));
                Ok(json!({"builds": [], "total": total}))
            } else {
                Ok(json!({
                    "build": {
                        "id": "b1", "project_id": "a1", "pipeline_id": "p1", "build_number": 1,
                        "status": "queued", "trigger_type": "manual", "config_snapshot": {"runs_on": self.runs_on},
                        "queued_at": 0, "created_at": 0, "updated_at": 0,
                    },
                    "events": [],
                    "queue": {"ahead": 2, "running": 1},
                }))
            };
            Box::pin(std::future::ready(answer))
        }
    }

    #[tokio::test]
    async fn a_queued_build_says_what_it_waits_for() {
        let runner = |status: &str| {
            json!({"id": "r1", "name": "Mac", "status": status, "capabilities": {},
                   "labels": ["macos"], "created_at": 0, "updated_at": 0})
        };
        let list = |runners: Vec<Value>, online: i64| {
            Some(json!({"total": runners.len(), "runners": runners, "online_total": online}))
        };
        for (runners, runs_on, cause) in [
            (list(vec![], 0), json!([]), "There is no runner yet."),
            (
                list(vec![runner("offline")], 0),
                json!([]),
                "Every runner is offline.",
            ),
            (
                list(vec![runner("online")], 1),
                json!(["linux"]),
                "No online runner has the label linux.",
            ),
            (
                list(vec![runner("busy")], 1),
                json!(["macos"]),
                "2 builds queued before it, and 1 running now.",
            ),
            (
                None,
                json!([]),
                "2 builds queued before it, and 1 running now.",
            ),
        ] {
            let api = Queued {
                runners,
                runs_on,
                paused: false,
                limit: Some(2),
            };
            let hint = what_it_waits_for(&api, "b1").await.unwrap().unwrap();
            assert_eq!(hint.cause, cause);
        }

        let mut api = Queued {
            runners: list(vec![runner("online")], 1),
            runs_on: json!(["macos"]),
            paused: false,
            limit: Some(1),
        };
        let hint = what_it_waits_for(&api, "b1").await.unwrap().unwrap();
        assert_eq!(
            hint.cause,
            "Its pipeline runs one build at a time, and one is running."
        );
        api.paused = true;
        let hint = what_it_waits_for(&api, "b1").await.unwrap().unwrap();
        assert_eq!(hint.cause, "Builds are paused.");
    }

    #[test]
    fn a_diagnosis_reads_cause_fix_tests_and_tail() {
        let diagnosis: BuildDiagnosis = serde_json::from_value(serde_json::json!({
            "build_id": "b1",
            "build_number": 12,
            "status": "failed",
            "failed_step": {"name": "build-android", "label": "Build Android", "exit_code": 1},
            "hint": {"line": "No space left on device", "sequence": 9, "category": "disk",
                     "cause": "The runner ran out of disk space.", "fix": "Free space on the runner."},
            "log_tail": ["Compiling", "No space left on device"],
            "log_tail_truncated": true,
            "failed_tests": [{"name": "login works", "message": "Expected true\nstack"}],
            "failed_tests_total": 3,
            "url": "https://oore.example/builds/b1"
        }))
        .unwrap();
        let text = render(&diagnosis);
        assert!(text.starts_with("Build #12 failed in step Build Android (exit 1)\n"));
        assert!(text.contains("Cause: The runner ran out of disk space.\nFix: Free space"));
        assert!(text.contains("3 failed tests:\n  login works: Expected true\n"));
        assert!(text.contains("Last 2 lines of the step:\n  Compiling\n"));
        assert!(text.ends_with("https://oore.example/builds/b1\n"));

        let mut ok = diagnosis;
        ok.status = "succeeded".into();
        assert_eq!(
            render(&ok),
            "Build #12 succeeded; it did not fail, so there is nothing to explain.\n"
        );
    }
}
