//! Build logs: which step a line belongs to, and which lines to keep.

use oore_contract::{BuildLogChunk, BuildLogsResponse};

use crate::api::{Api, OpError, Request};

const STEP_MARKER: &str = "[oore-step] ";
const PAGE: usize = 5000;

/// A `[oore-step]` line the runner writes when a step starts or ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepMarker {
    pub name: String,
    /// `None` when the step started, else how it ended.
    pub status: Option<String>,
    pub exit_code: Option<i64>,
}

impl StepMarker {
    pub fn parse(line: &str) -> Option<Self> {
        let json = line.trim().strip_prefix(STEP_MARKER)?;
        let value: serde_json::Value = serde_json::from_str(json).ok()?;
        let name = value.get("name")?.as_str()?.to_string();
        match value.get("event")?.as_str()? {
            "start" => Some(Self {
                name,
                status: None,
                exit_code: None,
            }),
            "end" => Some(Self {
                name,
                status: Some(
                    value
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("finished")
                        .to_string(),
                ),
                exit_code: value.get("exit_code").and_then(serde_json::Value::as_i64),
            }),
            _ => None,
        }
    }

    pub fn state(&self) -> &str {
        self.status.as_deref().unwrap_or("started")
    }

    pub fn describe(&self) -> String {
        match (&self.status, self.exit_code) {
            (None, _) => format!("{} started", self.name),
            (Some(status), Some(code)) if code != 0 => {
                format!("{} {status} (exit {code})", self.name)
            }
            (Some(status), _) => format!("{} {status}", self.name),
        }
    }
}

/// One line of a build's log, with the step it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LogLine {
    pub sequence: i64,
    pub stream: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    pub text: String,
}

/// Splits chunks into lines and names each line's step from the markers.
/// `current` carries the step across calls.
pub fn log_lines(chunks: &[BuildLogChunk], current: &mut Option<String>) -> Vec<LogLine> {
    let mut lines = Vec::new();
    for chunk in chunks {
        for text in chunk.content.lines() {
            if let Some(marker) = StepMarker::parse(text) {
                if marker.status.is_none() {
                    *current = Some(marker.name.clone());
                }
                lines.push(LogLine {
                    sequence: chunk.sequence,
                    stream: chunk.stream.clone(),
                    step: Some(marker.name.clone()),
                    text: format!("==> {}", marker.describe()),
                });
                continue;
            }
            lines.push(LogLine {
                sequence: chunk.sequence,
                stream: chunk.stream.clone(),
                step: current.clone(),
                text: text.to_string(),
            });
        }
    }
    lines
}

/// The filters `oore build logs` applies.
#[derive(Debug, Default, Clone)]
pub struct LogFilter {
    pub step: Option<String>,
    pub search: Option<String>,
    pub tail: Option<usize>,
}

impl LogFilter {
    pub fn is_set(&self) -> bool {
        self.step.is_some() || self.search.is_some() || self.tail.is_some()
    }

    fn keeps(&self, line: &LogLine) -> bool {
        let step_ok = self.step.as_deref().is_none_or(|wanted| {
            line.step
                .as_deref()
                .is_some_and(|step| step.eq_ignore_ascii_case(wanted.trim()))
        });
        let search_ok = self.search.as_deref().is_none_or(|wanted| {
            line.text
                .to_lowercase()
                .contains(&wanted.trim().to_lowercase())
        });
        step_ok && search_ok
    }

    /// The kept lines, and whether `tail` cut some.
    pub fn apply(&self, lines: Vec<LogLine>) -> (Vec<LogLine>, bool) {
        let mut kept: Vec<LogLine> = lines.into_iter().filter(|line| self.keeps(line)).collect();
        let mut truncated = false;
        if let Some(tail) = self.tail
            && kept.len() > tail
        {
            kept.drain(..kept.len() - tail);
            truncated = true;
        }
        (kept, truncated)
    }
}

/// Every stored log chunk of a build, page by page. With `server_filter`,
/// the daemon applies the step, tail and search filters. Also says how many
/// chunks there are, before `tail` cut some.
pub async fn fetch_chunks(
    api: &dyn Api,
    build_id: &str,
    after_sequence: Option<i64>,
    server_filter: Option<&LogFilter>,
) -> Result<(Vec<BuildLogChunk>, usize), OpError> {
    let mut chunks: Vec<BuildLogChunk> = Vec::new();
    loop {
        let mut request =
            Request::get(&["v1", "builds", build_id, "logs"], "log lookup").query("limit", PAGE);
        let after = chunks.last().map(|last| last.sequence).or(after_sequence);
        request = request.maybe("after_sequence", after);
        if let Some(filter) = server_filter {
            if let Some(step) = &filter.step {
                request = request.query("step", step);
            }
            if let Some(search) = &filter.search {
                request = request.query("search", search);
            }
            if let Some(tail) = filter.tail {
                request = request.query("tail", tail);
            }
        }
        let page: BuildLogsResponse = api.read(request).await?;
        let full = page.logs.len() >= PAGE;
        chunks.extend(page.logs);
        // A filtered answer is one page.
        if !full || server_filter.is_some_and(|filter| filter.tail.is_some()) {
            return Ok((chunks, usize::try_from(page.total).unwrap_or(0)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(sequence: i64, content: &str) -> BuildLogChunk {
        BuildLogChunk {
            sequence,
            content: content.to_string(),
            stream: "stdout".to_string(),
        }
    }

    fn start(name: &str) -> String {
        format!(
            "{STEP_MARKER}{}",
            serde_json::json!({ "event": "start", "name": name, "command": "x" })
        )
    }

    fn end(name: &str, status: &str, code: i64) -> String {
        format!(
            "{STEP_MARKER}{}",
            serde_json::json!({ "event": "end", "name": name, "status": status, "exit_code": code })
        )
    }

    #[test]
    fn markers_name_each_line_step_and_filters_apply() {
        let chunks = vec![
            chunk(1, &format!("{}\nResolving dependencies", start("Install"))),
            chunk(2, &end("Install", "succeeded", 0)),
            chunk(3, &start("Build Android")),
            chunk(4, "Compiling\nerror: boom\nFAILURE"),
            chunk(5, &end("Build Android", "failed", 1)),
        ];
        let mut current = None;
        let lines = log_lines(&chunks, &mut current);
        assert_eq!(lines[0].text, "==> Install started");
        assert_eq!(lines[1].step.as_deref(), Some("Install"));
        assert_eq!(lines[5].step.as_deref(), Some("Build Android"));
        assert_eq!(
            lines.last().unwrap().text,
            "==> Build Android failed (exit 1)"
        );

        let step = LogFilter {
            step: Some("build android".into()),
            ..LogFilter::default()
        };
        let (kept, truncated) = step.apply(lines.clone());
        assert_eq!(kept.len(), 5);
        assert!(!truncated);

        let search = LogFilter {
            search: Some("ERROR".into()),
            tail: Some(1),
            ..LogFilter::default()
        };
        let (kept, _) = search.apply(lines.clone());
        assert_eq!(
            kept.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["error: boom"]
        );

        let tail = LogFilter {
            tail: Some(2),
            ..LogFilter::default()
        };
        let (kept, truncated) = tail.apply(lines);
        assert_eq!(kept.len(), 2);
        assert!(truncated);
    }
}
