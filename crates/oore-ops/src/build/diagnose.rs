use oore_contract::{
    BuildDetailResponse, BuildFailureHint, BuildFailureHintResponse, BuildTestResultsResponse,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{is_failure, is_finished};
use crate::api::{Api, OpError, Request};
use crate::args::{Bounded, Id};
use crate::logs::{LogFilter, fetch_chunks, log_lines};
use crate::{Command, Cx, Effect, Meta, Op};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiagnoseBuild {
    /// The build's ID.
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
        title: "Explain a failed build",
        about: "Explain why a build failed: the step, the likely cause and fix, the failed tests \
                and the last lines of the log.",
        for_agents: "Start here for any failed build.",
        calls: &[
            "get_build_diagnosis",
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
    type Out = Diagnosis;
    type View = Diagnosis;

    async fn run(&self, cx: &Cx<'_>) -> Result<Diagnosis, OpError> {
        let build_id = self.build_id.as_str();
        let request = Request::get(&["v1", "builds", build_id, "diagnosis"], "build diagnosis")
            .query("tail", self.tail);
        match cx.api.read_if_supported(request).await? {
            Some(diagnosis) => Ok(diagnosis),
            // A missing route or a missing build; the build lookup in here
            // tells which.
            None => diagnose_from_parts(cx.api, build_id, self.tail.get() as usize).await,
        }
    }

    fn view(&self, out: Diagnosis) -> Diagnosis {
        out
    }

    fn text(&self, out: &Diagnosis) -> String {
        render(out)
    }
}

/// Why a build failed, as `GET /v1/builds/{id}/diagnosis` answers.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Diagnosis {
    pub build_id: String,
    pub build_number: i64,
    pub status: String,
    #[serde(default)]
    pub failed_step: Option<FailedStep>,
    /// The likely cause and fix.
    #[serde(default)]
    pub hint: Option<BuildFailureHint>,
    #[serde(default)]
    pub log_tail: Vec<String>,
    /// More lines came before `log_tail`.
    #[serde(default)]
    pub log_tail_truncated: bool,
    #[serde(default)]
    pub failed_tests: Vec<FailedTest>,
    #[serde(default)]
    pub failed_tests_total: i64,
    /// The build in the web app.
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FailedStep {
    pub name: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FailedTest {
    pub name: String,
    #[serde(default)]
    pub message: Option<String>,
}

/// Builds the diagnosis from the separate calls, for a daemon without
/// `GET /v1/builds/{id}/diagnosis`.
async fn diagnose_from_parts(
    api: &dyn Api,
    build_id: &str,
    tail: usize,
) -> Result<Diagnosis, OpError> {
    let detail: BuildDetailResponse = api
        .read(Request::get(&["v1", "builds", build_id], "build lookup"))
        .await?;
    let build = detail.build;
    let mut diagnosis = Diagnosis {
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
            .map(|step| FailedStep {
                name: step.name.clone(),
                label: None,
                exit_code: step.exit_code.map(i64::from),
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
            .map(|failure| FailedTest {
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

fn render(diagnosis: &Diagnosis) -> String {
    let status = diagnosis.status.replace('_', " ");
    let mut out = format!("Build #{} {status}", diagnosis.build_number);
    if !is_failure(&diagnosis.status) {
        out.push_str(if is_finished(&diagnosis.status) {
            "; it did not fail, so there is nothing to explain.\n"
        } else {
            "; it has not finished.\n"
        });
        return out;
    }
    match &diagnosis.failed_step {
        Some(step) => {
            out.push_str(&format!(
                " in step {}",
                step.label.as_deref().unwrap_or(&step.name)
            ));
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
    use super::*;

    #[test]
    fn a_diagnosis_reads_cause_fix_tests_and_tail() {
        let diagnosis: Diagnosis = serde_json::from_value(serde_json::json!({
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
