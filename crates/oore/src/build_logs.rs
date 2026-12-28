//! Build logs from the terminal: `oore build logs`, `oore build why`, and
//! the live log stream that `oore build watch` reads step changes from.

use clap::Args;
use oore_contract::{BuildDetailResponse, BuildLogChunk};
use oore_ops::build::{DiagnoseBuild, ReadBuildLog};
use oore_ops::logs::{LogFilter, LogLine, log_lines};
use oore_ops::{Op as _, Request, ServerEvent};

use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, exit, print_json, print_json_line};

/// How long to wait before opening an ended log stream again.
const REOPEN_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// Splits a byte stream into server-sent events.
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    // Bytes, because a chunk can end inside a character.
    buffer: Vec<u8>,
}

impl SseParser {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<ServerEvent> {
        self.buffer
            .extend(bytes.iter().filter(|byte| **byte != b'\r'));
        let mut events = Vec::new();
        while let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\n\n") {
            let block: Vec<u8> = self.buffer.drain(..end + 2).collect();
            let block = String::from_utf8_lossy(&block);
            let mut event = ServerEvent {
                event: "message".to_string(),
                ..ServerEvent::default()
            };
            let mut data = Vec::new();
            for line in block.lines() {
                if line.starts_with(':') {
                    continue;
                }
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => event.event = value.to_string(),
                    "data" => data.push(value),
                    "id" => event.id = Some(value.to_string()),
                    _ => {}
                }
            }
            if data.is_empty() && event.event == "message" {
                continue;
            }
            event.data = data.join("\n");
            events.push(event);
        }
        events
    }
}

#[derive(Debug, Args)]
pub(crate) struct BuildLogsArgs {
    #[command(flatten)]
    op: ReadBuildLog,

    /// Keep printing new lines until the build finishes, then exit as
    /// `oore build watch` does.
    #[arg(long, short = 'f')]
    follow: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print `{"build_id", "lines", "truncated"}`. With -f, one JSON line
    /// per log line instead.
    #[arg(long)]
    json: bool,
}

fn print_lines(lines: &[LogLine], json_lines: bool) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut stdout = std::io::stdout();
    for line in lines {
        if json_lines {
            print_json_line(line)?;
        } else {
            writeln!(stdout, "{}", line.text)?;
        }
    }
    Ok(())
}

pub(crate) async fn handle_build_logs(args: BuildLogsArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let log = crate::ops::answer(&api, &args.op).await?;
    if args.json && !args.follow {
        return print_json(&log);
    }
    print_lines(&log.lines, args.json)?;
    if !args.follow {
        return Ok(());
    }
    let follow_filter = LogFilter {
        tail: None,
        ..args.op.filter()
    };
    let build_id = args.op.build_id.as_str();
    let mut current = log.step;
    let mut last = log.last_sequence;
    // The daemon ends a stream every few minutes, and a connection can drop;
    // go on from the last line until the build itself has finished.
    let mut cut_after_finish = 0;
    let build = loop {
        let mut done = false;
        let mut stream = crate::ops::stream(
            &api,
            &Request::get(&["v1", "builds", build_id, "logs", "stream"], "log stream"),
            last,
        )
        .await?;
        while let Ok(Some(event)) = stream.next().await {
            if event.event == "done" {
                done = true;
                break;
            }
            if event.event != "log" {
                continue;
            }
            let Ok(chunk) = serde_json::from_str::<BuildLogChunk>(&event.data) else {
                continue;
            };
            if last.is_some_and(|last| chunk.sequence <= last) {
                continue;
            }
            last = Some(chunk.sequence);
            let (lines, _) = follow_filter.apply(log_lines(&[chunk], &mut current));
            print_lines(&lines, args.json)?;
        }
        let detail: BuildDetailResponse = api
            .get(&format!("/v1/builds/{build_id}"), "build lookup")
            .await?;
        if oore_ops::build::is_finished(&detail.build.status) {
            if done {
                break detail.build;
            }
            // The last lines may not have arrived, so read on from there.
            cut_after_finish += 1;
            anyhow::ensure!(cut_after_finish < 5, "the log stream was cut");
        }
        tokio::time::sleep(REOPEN_AFTER).await;
    };
    if build.status == "succeeded" {
        return Ok(());
    }
    Err(CliError::outcome(
        exit::FAILED,
        "build_not_succeeded",
        format!(
            "Build #{} {}",
            build.build_number,
            build.status.replace('_', " ")
        ),
    )
    .into())
}

#[derive(Debug, Args)]
pub(crate) struct BuildWhyArgs {
    #[command(flatten)]
    op: DiagnoseBuild,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Also ask the instance's language model to explain the failure and how
    /// to fix it. Needs AI explanations turned on in Settings > AI and agents.
    #[arg(long)]
    explain: bool,

    /// With --explain, write a new explanation even when one is stored.
    #[arg(long, requires = "explain")]
    refresh: bool,

    /// Print the diagnosis as JSON, the shape of `GET /v1/builds/{id}/diagnosis`.
    /// With --explain it has an `explanation` field, the shape of
    /// `POST /v1/builds/{id}/explanation`.
    #[arg(long)]
    json: bool,
}

/// A language model's explanation, as `GET /v1/builds/{id}/explanation`
/// answers.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct BuildExplanation {
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) summary: Option<String>,
    #[serde(default)]
    pub(crate) cause: Option<String>,
    #[serde(default)]
    pub(crate) fix_steps: Vec<String>,
    #[serde(default)]
    pub(crate) category: Option<String>,
    #[serde(default)]
    pub(crate) confidence: Option<String>,
    #[serde(default)]
    pub(crate) relevant_lines: Vec<String>,
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) error: Option<oore_contract::ExplanationError>,
    #[serde(flatten)]
    pub(crate) rest: serde_json::Map<String, serde_json::Value>,
}

/// Model-written text without terminal control characters.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect::<String>()
        .trim()
        .to_string()
}

pub(crate) fn render_explanation(explanation: &BuildExplanation) -> String {
    let mut out = format!(
        "{}\n\n{}\n",
        printable(explanation.summary.as_deref().unwrap_or_default()),
        printable(explanation.cause.as_deref().unwrap_or_default())
    );
    if !explanation.fix_steps.is_empty() {
        out.push_str("\nTo fix it:\n");
        for (i, step) in explanation.fix_steps.iter().enumerate() {
            out.push_str(&format!("  {}. {}\n", i + 1, printable(step)));
        }
    }
    if !explanation.relevant_lines.is_empty() {
        out.push_str("\nFrom the log:\n");
        for line in &explanation.relevant_lines {
            out.push_str(&format!("  {}\n", printable(line)));
        }
    }
    let mut about = vec![
        printable(&explanation.model)
            .chars()
            .take(100)
            .collect::<String>(),
    ];
    if let Some(category) = &explanation.category {
        about.push(category.clone());
    }
    if let Some(confidence) = &explanation.confidence {
        about.push(format!("{confidence} confidence"));
    }
    out.push_str(&format!(
        "\nWritten by AI ({}). Check it before acting on it.\n",
        about.join(", ")
    ));
    out
}

/// Asks for an explanation and waits up to five minutes for it.
async fn fetch_explanation(
    api: &Api,
    build_id: &str,
    refresh: bool,
    quiet: bool,
) -> anyhow::Result<BuildExplanation> {
    let url = api.url_with(&["v1", "builds", build_id, "explanation"])?;
    let mut explanation: BuildExplanation = api
        .post_url(
            url.clone(),
            &serde_json::json!({ "refresh": refresh }),
            "build explanation",
        )
        .await?;
    if explanation.status == "pending" && !quiet {
        eprintln!("Asking the model, this can take a minute…");
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    while explanation.status == "pending" {
        if std::time::Instant::now() > deadline {
            return Err(CliError::new(
                exit::FAILED,
                "ai_timeout",
                "the explanation is still being written",
            )
            .with_hint("Run the same command again in a minute.")
            .into());
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        explanation = api
            .send(api.client.get(url.clone()), "build explanation")
            .await?;
    }
    Ok(explanation)
}

pub(crate) async fn handle_build_why(args: BuildWhyArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let diagnosis = crate::ops::answer(&api, &args.op).await?;
    if !args.explain {
        return if args.json {
            print_json(&diagnosis)
        } else {
            print!("{}", args.op.text(&diagnosis));
            Ok(())
        };
    }

    let failed = matches!(diagnosis.status.as_str(), "failed" | "timed_out");
    if !args.json {
        print!("{}", args.op.text(&diagnosis));
    }
    let result = if failed {
        Some(fetch_explanation(&api, args.op.build_id.as_str(), args.refresh, args.json).await)
    } else {
        None
    };
    if args.json {
        let mut value = serde_json::to_value(&diagnosis)?;
        match result {
            Some(Ok(explanation)) => value["explanation"] = serde_json::to_value(explanation)?,
            Some(Err(e)) => value["explanation_error"] = serde_json::json!(e.to_string()),
            None => value["explanation"] = serde_json::Value::Null,
        }
        return print_json(&value);
    }
    match result {
        Some(Ok(explanation)) => {
            println!("\n── AI explanation ──\n");
            match (&explanation.status[..], &explanation.error) {
                ("failed", Some(error)) => eprintln!("Could not explain it: {}", error.message),
                _ => print!("{}", render_explanation(&explanation)),
            }
        }
        Some(Err(e)) => eprintln!("\nCould not explain it: {e:#}"),
        None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_events_split_across_chunks() {
        let mut parser = SseParser::default();
        assert!(parser.push(b"event: log\nid: 4\ndata: {\"a\"").is_empty());
        let events = parser.push(b":1}\n\n: keep-alive\n\nevent: done\ndata: build_finished\n\n");
        assert_eq!(
            events,
            vec![
                ServerEvent {
                    event: "log".into(),
                    data: "{\"a\":1}".into(),
                    id: Some("4".into()),
                },
                ServerEvent {
                    event: "done".into(),
                    data: "build_finished".into(),
                    id: None,
                },
            ]
        );
    }

    #[test]
    fn a_character_cut_by_a_chunk_survives() {
        let mut parser = SseParser::default();
        let bytes = "data: Fertig für Größe\r\n\r\n".as_bytes();
        let events: Vec<ServerEvent> = bytes
            .iter()
            .flat_map(|byte| parser.push(std::slice::from_ref(byte)))
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "Fertig für Größe");
    }

    #[test]
    fn an_explanation_reads_summary_steps_and_model() {
        let explanation: BuildExplanation = serde_json::from_value(serde_json::json!({
            "build_id": "b1",
            "status": "ready",
            "category": "dependencies",
            "summary": "Dependency resolution failed.",
            "cause": "intl ^0.20.0 does not exist.",
            "fix_steps": ["Pin `intl` to ^0.19.0", "Run `flutter pub get`"],
            "confidence": "high",
            "relevant_lines": ["version solving failed."],
            "provider": "anthropic",
            "model": "claude-opus-5-5",
            "created_at": 1
        }))
        .unwrap();
        let text = render_explanation(&explanation);
        assert!(text.starts_with("Dependency resolution failed.\n"));
        assert!(text.contains("  2. Run `flutter pub get`\n"));
        assert!(text.contains("  version solving failed.\n"));
        assert!(text.contains("(claude-opus-5-5, dependencies, high confidence)"));
        assert_eq!(
            serde_json::to_value(&explanation).unwrap()["provider"],
            "anthropic"
        );
    }
}
