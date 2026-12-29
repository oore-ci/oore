use oore_contract::{BuildDetailResponse, BuildLogChunk};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{calls_to_find_a_build, is_finished, resolve};
use crate::api::{OpError, Request};
use crate::app::same_name;
use crate::args::Id;
use crate::logs::{LogFilter, LogLine, StepMarker, fetch_chunks, log_lines};
use crate::text::filled;
use crate::{Command, Cx, Effect, Meta, Op};

/// One line is cut to this many characters for an agent.
const MAX_LINE_CHARS: usize = 400;
/// All lines together stay under this many characters.
const MAX_TOTAL_CHARS: usize = 24_000;
/// How many lines an agent gets when it does not say.
const DEFAULT_LINES: usize = 100;

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadBuildLog {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Only the lines of this step, such as "Build Android". A part of the
    /// name will do.
    #[arg(long)]
    pub step: Option<String>,

    /// Only the last N lines.
    #[arg(long, value_name = "N")]
    pub tail: Option<u32>,

    /// Only lines that contain this text, ignoring case.
    #[arg(long)]
    pub search: Option<String>,

    /// Only lines after this sequence, to read on from an earlier answer.
    #[arg(long = "after", value_name = "SEQUENCE")]
    pub after_sequence: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct BuildLog {
    pub build_id: String,
    pub lines: Vec<LogLine>,
    pub truncated: bool,
    /// The last stored chunk that was read, to follow the log from there.
    #[serde(skip)]
    pub last_sequence: Option<i64>,
    /// The step at the end, for lines that come later.
    #[serde(skip)]
    pub step: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BuildLogView {
    /// Each starts with its sequence.
    pub lines: Vec<String>,
    /// Lines were left out.
    pub truncated: bool,
    pub note: Option<&'static str>,
}

impl Op for ReadBuildLog {
    const META: Meta = Meta {
        tool: "get_build_logs",
        command: Command::Is("build logs"),
        title: "Read build logs",
        about: "Read a build's log.",
        for_agents: "Answers the last 100 lines unless tail says otherwise; narrow it with step \
                     and search.",
        calls: calls_to_find_a_build!["get_build_logs", "get_instance_meta", "get_build"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = BuildLog;
    type View = BuildLogView;

    async fn run(&self, cx: &Cx<'_>) -> Result<BuildLog, OpError> {
        let build_id = &resolve(cx, &self.build_id).await?;
        let mut filter = self.filter();
        if let Some(step) = &filter.step {
            filter.step = Some(step_name(cx, build_id, step).await?);
        }
        // An older daemon ignores the filters, so they run here instead.
        let on_server = filter.is_set() && server_filters(cx).await;
        let (chunks, total) = fetch_chunks(
            cx.api,
            build_id,
            self.after_sequence,
            on_server.then_some(&filter),
        )
        .await?;
        let mut step = None;
        let lines = log_lines(&chunks, &mut step);
        // `tail` can cut the marker that names the step; without any marker,
        // every line the daemon kept is from the step asked for.
        if on_server
            && step.is_none()
            && !lines.is_empty()
            && !chunks
                .iter()
                .flat_map(|chunk| chunk.content.lines())
                .any(|line| StepMarker::parse(line).is_some())
        {
            step = filter.step.clone();
        }
        let (lines, truncated) = match on_server {
            true => (lines, chunks.len() < total),
            false => filter.apply(lines),
        };
        Ok(BuildLog {
            build_id: build_id.to_string(),
            lines,
            truncated,
            last_sequence: chunks.last().map(|chunk: &BuildLogChunk| chunk.sequence),
            step,
        })
    }

    fn view(&self, out: BuildLog) -> BuildLogView {
        let most = self.tail.map_or(DEFAULT_LINES, |tail| tail as usize);
        let mut room = MAX_TOTAL_CHARS;
        // The newest lines that fit.
        let mut lines: Vec<String> = out
            .lines
            .iter()
            .rev()
            .take(most)
            .map(|line| {
                let mut text: String = line.text.chars().take(MAX_LINE_CHARS).collect();
                if text.len() < line.text.len() {
                    text.push_str(" [line cut]");
                }
                format!("{} {text}", line.sequence)
            })
            .take_while(|line| {
                let fits = line.len() <= room;
                room = room.saturating_sub(line.len());
                fits
            })
            .collect();
        lines.reverse();
        let truncated = out.truncated || lines.len() < out.lines.len();
        BuildLogView {
            note: if lines.is_empty() && self.filter().is_set() {
                Some("No line fits. get_build lists the steps by name.")
            } else if truncated {
                Some("These are the last lines. Narrow with step or search to see others.")
            } else {
                None
            },
            truncated,
            lines,
        }
    }

    fn text(&self, out: &BuildLog) -> String {
        out.lines
            .iter()
            .flat_map(|line| [line.text.as_str(), "\n"])
            .collect()
    }
}

impl ReadBuildLog {
    pub fn filter(&self) -> LogFilter {
        LogFilter {
            step: filled(self.step.as_deref()).map(str::to_string),
            search: filled(self.search.as_deref()).map(str::to_string),
            tail: self.tail.map(|tail| tail as usize),
        }
    }
}

/// The step of this build that `value` names: its whole name, or a part that
/// only one step has.
async fn step_name(cx: &Cx<'_>, build_id: &str, value: &str) -> Result<String, OpError> {
    let build = Request::get(&["v1", "builds", build_id], "build lookup");
    let build = cx.api.read::<BuildDetailResponse>(build).await?.build;
    let steps: Vec<String> = build
        .step_results
        .unwrap_or_default()
        .into_iter()
        .map(|step| step.name)
        .collect();
    pick_step(steps, value, is_finished(&build.status))
}

fn pick_step(steps: Vec<String>, value: &str, finished: bool) -> Result<String, OpError> {
    if let Some(step) = steps.iter().find(|step| same_name(step, value)) {
        return Ok(step.clone());
    }
    let part = value.to_lowercase();
    let close: Vec<&String> = steps
        .iter()
        .filter(|step| step.to_lowercase().contains(&part))
        .collect();
    if let [step] = close.as_slice() {
        return Ok((*step).clone());
    }
    // A build that still runs reports a step once it is over, so the log may
    // already have one that is not listed.
    if steps.is_empty() || (close.is_empty() && !finished) {
        return Ok(value.to_string());
    }
    Err(OpError::not_found(match close.len() {
        0 => format!("this build has no step '{value}'"),
        count => format!("{count} steps of this build match '{value}'"),
    })
    .with_hint(format!("Its steps are: {}", steps.join(", "))))
}

async fn server_filters(cx: &Cx<'_>) -> bool {
    #[derive(Deserialize)]
    struct Features {
        #[serde(default)]
        features: Vec<String>,
    }
    cx.api
        .read::<Features>(Request::get(&["v1", "meta"], "feature lookup"))
        .await
        .is_ok_and(|meta| meta.features.iter().any(|feature| feature == "log_filters"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(tail: Option<u32>, lines: usize, width: usize) -> BuildLogView {
        let op = ReadBuildLog {
            build_id: "b1".parse().unwrap(),
            step: None,
            tail,
            search: None,
            after_sequence: None,
        };
        op.view(BuildLog {
            build_id: "b1".into(),
            lines: (0..lines)
                .map(|sequence| LogLine {
                    sequence: sequence as i64,
                    stream: "stdout".into(),
                    step: None,
                    text: "x".repeat(width),
                })
                .collect(),
            truncated: false,
            last_sequence: None,
            step: None,
        })
    }

    #[test]
    fn a_step_goes_by_a_part_of_its_name() {
        let pick = |value: &str, finished| {
            let steps = ["Install", "Build Android", "Build iOS"];
            pick_step(steps.map(str::to_string).to_vec(), value, finished)
        };
        assert_eq!(pick("install", true).unwrap(), "Install");
        assert_eq!(pick("android", true).unwrap(), "Build Android");
        let several = pick("build", true).unwrap_err();
        assert!(several.message.contains("2 steps"), "{}", several.message);
        let none = pick("sign", true).unwrap_err();
        assert!(none.hint.unwrap().contains("Install, Build Android"));
        // It may not have ended yet.
        assert_eq!(pick("sign", false).unwrap(), "sign");
    }

    #[test]
    fn agents_get_the_newest_lines_that_fit() {
        let few = view(Some(5), 3, 2);
        assert_eq!(few.lines, ["0 xx", "1 xx", "2 xx"]);
        assert!(!few.truncated);

        let tail = view(None, 2000, 2);
        assert_eq!(tail.lines.len(), DEFAULT_LINES);
        assert_eq!(tail.lines.last().unwrap(), "1999 xx");
        assert!(tail.truncated);

        let huge = view(Some(500), 2000, 1000);
        assert!(huge.lines.concat().len() <= MAX_TOTAL_CHARS);
        assert!(huge.lines.last().unwrap().ends_with(" [line cut]"));
        assert!(huge.truncated);
    }
}
