use std::fmt;
use std::time::Duration;

use oore_contract::{Build, BuildDetailResponse, BuildLogChunk, BuildReleaseOutcome};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::{calls_to_find_a_build, headline, is_failure, is_finished, resolve, view::BuildRow};
use crate::api::{Events, OpError, Request};
use crate::args::Id;
use crate::logs::StepMarker;
use crate::{Command, Cx, Effect, Failure, Meta, Op, exit};

/// The longest the daemon holds one request open.
const HOLD: Duration = Duration::from_secs(50);

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitForBuild {
    /// The build: its ID, its number as Oore shows it (12, or Kite#12 when
    /// several apps have one), or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Keep waiting after the build succeeds until the store is done with
    /// its release: live, rejected, failed, or blocked until someone acts.
    #[arg(long)]
    #[serde(default)]
    pub store: bool,

    /// Stop waiting after this many seconds.
    #[arg(long = "timeout", value_name = "SECONDS")]
    pub timeout_seconds: Option<u32>,
}

/// How a wait ended.
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Waited {
    /// Nothing more to wait for.
    Settled { build: Build },
    /// Time ran out first.
    StillGoing { build: Build },
}

impl Waited {
    fn build(&self) -> &Build {
        match self {
            Self::Settled { build } | Self::StillGoing { build } => build,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WaitView {
    /// False when the time ran out first.
    pub done: bool,
    pub status: String,
    pub build: BuildRow,
    /// How far the store release got.
    pub release_outcome: Option<BuildReleaseOutcome>,
    /// When done is false: wait this long, then call again.
    pub next_check_seconds: Option<u32>,
    pub next: Option<String>,
}

/// What happened while waiting.
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Change<'a> {
    /// The build's status or store answer changed.
    Status {
        build_id: &'a str,
        build_number: i64,
        status: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        release_outcome: Option<BuildReleaseOutcome>,
        #[serde(skip)]
        headline: &'a str,
    },
    /// A step started or ended.
    Step {
        build_id: &'a str,
        name: &'a str,
        state: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
        #[serde(skip)]
        description: String,
    },
}

impl fmt::Display for Change<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status { headline, .. } => f.write_str(headline),
            Self::Step { description, .. } => write!(f, "  {description}"),
        }
    }
}

impl Op for WaitForBuild {
    const META: Meta = Meta {
        tool: "wait_for_build",
        command: Command::Is("build watch"),
        title: "Wait for a build",
        about: "Follow a build to its result, or wait until its store release settles.",
        for_agents: "Answers within a minute. If done is false, call it again after \
                     next_check_seconds. Builds take 10 to 40 minutes.",
        calls: calls_to_find_a_build!["get_build", "stream_build_logs"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = Waited;
    type View = WaitView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Waited, OpError> {
        let asked = self
            .timeout_seconds
            .map(|seconds| Duration::from_secs(seconds.into()));
        let limit = [asked, cx.longest_wait].into_iter().flatten().min();
        let deadline = limit.map(|limit| Instant::now() + limit);
        let id = &resolve(cx, &self.build_id).await?;
        let mut headline_told = String::new();
        let mut steps = Steps::default();
        let mut build = self.fetch(cx, id, None).await?;
        let mut misses = 0;
        loop {
            let headline = headline(&build);
            if headline != headline_told {
                cx.report(&Change::Status {
                    build_id: &build.id,
                    build_number: build.build_number,
                    status: &build.status,
                    release_outcome: build.release_outcome,
                    headline: &headline,
                })?;
                headline_told = headline;
            }
            if self.is_done(&build) {
                return Ok(Waited::Settled { build });
            }
            let left = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => HOLD,
            };
            if left.is_zero() {
                return Ok(Waited::StillGoing { build });
            }
            let pause = cx.poll.min(left);
            if steps.follow(cx, &build, pause).await? {
                build = match self.fetch(cx, id, None).await {
                    Err(error) if passes(&error, &mut misses) => build,
                    answer => {
                        misses = 0;
                        answer?
                    }
                };
                continue;
            }
            // The daemon holds the request until the build changes. One that
            // cannot answers at once, so then pause before asking again.
            let started = Instant::now();
            let seen = build.updated_at;
            build = match self.fetch(cx, id, Some((left.min(HOLD), seen))).await {
                Err(error) if error.status == Some(429) || passes(&error, &mut misses) => build,
                answer => {
                    misses = 0;
                    answer?
                }
            };
            if build.updated_at == seen && !self.is_done(&build) {
                tokio::time::sleep(pause.saturating_sub(started.elapsed())).await;
            }
        }
    }

    fn view(&self, out: Waited) -> WaitView {
        let done = matches!(out, Waited::Settled { .. });
        let (Waited::Settled { build } | Waited::StillGoing { build }) = out;
        let next = match (done, is_failure(&build.status)) {
            (false, _) => Some("The build is still going. Call wait_for_build again."),
            (true, true) => Some("Call diagnose_build to see why it failed."),
            (true, false) => None,
        };
        WaitView {
            done,
            status: build.status.clone(),
            release_outcome: build.release_outcome,
            next_check_seconds: (!done).then_some(match build.status.as_str() {
                "queued" | "scheduled" => 30,
                _ => 15,
            }),
            next: next.map(str::to_string),
            build: build.into(),
        }
    }

    fn text(&self, out: &Waited) -> String {
        match out {
            Waited::StillGoing { .. } => "Stopped waiting; the build is still going.\n".into(),
            Waited::Settled { build }
                if !self.store
                    && build.status == "succeeded"
                    && build.release_outcome.is_some_and(|o| !o.is_settled()) =>
            {
                "Add --store to wait for the store too.\n".into()
            }
            Waited::Settled { .. } => String::new(),
        }
    }

    fn failure(&self, out: &Waited) -> Option<Failure> {
        let (exit, code) = match out {
            Waited::StillGoing { .. } => (exit::FAILED, "still_going"),
            Waited::Settled { build } if build.status != "succeeded" => {
                (exit::FAILED, "build_not_succeeded")
            }
            Waited::Settled { build } => match build.release_outcome {
                Some(
                    BuildReleaseOutcome::Blocked
                    | BuildReleaseOutcome::Rejected
                    | BuildReleaseOutcome::Failed,
                ) if self.store => (exit::STORE_REFUSED, "store_refused"),
                _ => return None,
            },
        };
        Some(Failure {
            exit,
            code,
            message: headline(out.build()),
        })
    }
}

/// Server errors in a row that a wait sits out. A busy server answers 500
/// for a moment, and a wait of half an hour should not end on that.
const MISSES_ALLOWED: u32 = 5;

/// Whether a failed lookup is one to ask again after: the server's own
/// trouble, and not yet too many in a row.
fn passes(error: &OpError, misses: &mut u32) -> bool {
    let servers = error.status.is_some_and(|status| status >= 500);
    if servers && *misses < MISSES_ALLOWED {
        *misses += 1;
        return true;
    }
    false
}

impl WaitForBuild {
    /// The build now, or with `hold` once it has changed since `updated_at`
    /// or the time is up.
    async fn fetch(
        &self,
        cx: &Cx<'_>,
        id: &str,
        hold: Option<(Duration, i64)>,
    ) -> Result<Build, OpError> {
        let mut request = Request::get(&["v1", "builds", id], "build lookup");
        if let Some((wait, updated_at)) = hold {
            request = request
                .query("wait", wait.as_secs().max(1))
                .query("since_updated_at", updated_at);
        }
        let detail: BuildDetailResponse = cx.api.read(request).await?;
        Ok(detail.build)
    }

    /// Whether there is nothing more to wait for: the build has finished
    /// and, when the store's answer was asked for, the store is done too.
    fn is_done(&self, build: &Build) -> bool {
        is_finished(&build.status)
            && (!self.store
                || build.status != "succeeded"
                || build
                    .release_outcome
                    .is_none_or(BuildReleaseOutcome::is_settled))
    }
}

/// Reports steps as they start and end, from the live log.
#[derive(Default)]
struct Steps {
    stream: Option<Box<dyn Events>>,
    last_sequence: Option<i64>,
}

impl Steps {
    /// Follows the log for up to `pause`. False when there is no log to
    /// follow.
    async fn follow(
        &mut self,
        cx: &Cx<'_>,
        build: &Build,
        pause: Duration,
    ) -> Result<bool, OpError> {
        let running =
            !is_finished(&build.status) && !matches!(build.status.as_str(), "queued" | "pending");
        if self.stream.is_none() && running {
            let request =
                Request::get(&["v1", "builds", &build.id, "logs", "stream"], "log stream");
            self.stream = cx.api.events(request, self.last_sequence).await;
        }
        let Some(stream) = self.stream.as_mut() else {
            return Ok(false);
        };
        let until = Instant::now() + pause;
        while let Ok(event) = tokio::time::timeout_at(until, stream.next()).await {
            let Some(event) = event.filter(|event| event.event != "done") else {
                // Ended or cut while the build may still run: the next call
                // goes on from the last line, once the build has been read.
                self.stream = None;
                return Ok(false);
            };
            if event.event != "log" {
                continue;
            }
            let Ok(chunk) = serde_json::from_str::<BuildLogChunk>(&event.data) else {
                continue;
            };
            self.last_sequence = Some(chunk.sequence);
            for marker in chunk.content.lines().filter_map(StepMarker::parse) {
                cx.report(&Change::Step {
                    build_id: &build.id,
                    name: &marker.name,
                    state: marker.state(),
                    exit_code: marker.exit_code,
                    description: marker.describe(),
                })?;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use serde_json::{Value, json};

    use super::*;
    use crate::{Api, BoxFuture, ServerEvent};

    /// Answers each call with the next build, and the last one from then on.
    struct Script {
        builds: Mutex<VecDeque<Value>>,
        /// One entry per stream the operation opens.
        events: Mutex<VecDeque<VecDeque<ServerEvent>>>,
        asked: Mutex<Vec<String>>,
    }

    impl Script {
        fn new(builds: Vec<Value>) -> Self {
            Self {
                builds: Mutex::new(builds.into()),
                events: Mutex::default(),
                asked: Mutex::default(),
            }
        }
    }

    /// A `quiet` event is a log that stays open with nothing new in it.
    struct Told(VecDeque<ServerEvent>);

    impl Events for Told {
        fn next(&mut self) -> BoxFuture<'_, Option<ServerEvent>> {
            match self.0.pop_front() {
                Some(event) if event.event == "quiet" => Box::pin(std::future::pending()),
                event => Box::pin(std::future::ready(event)),
            }
        }
    }

    impl Api for Script {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Value, OpError>> {
            self.asked.lock().unwrap().push(request.target());
            let mut builds = self.builds.lock().unwrap();
            let build = match builds.len() {
                1 => builds[0].clone(),
                _ => builds.pop_front().unwrap(),
            };
            // A null in the script is a server that could not answer.
            let answer = if build.is_null() {
                let mut error = OpError::new("store_error", "Failed to fetch build events");
                error.status = Some(500);
                Err(error)
            } else {
                Ok(json!({"build": build, "events": []}))
            };
            Box::pin(std::future::ready(answer))
        }

        fn events(&self, _: Request, _: Option<i64>) -> BoxFuture<'_, Option<Box<dyn Events>>> {
            let events = self.events.lock().unwrap().pop_front();
            Box::pin(std::future::ready(
                events.map(|events| Box::new(Told(events)) as Box<dyn Events>),
            ))
        }
    }

    fn build(status: &str, updated_at: i64) -> Value {
        json!({
            "id": "b1", "project_id": "p1", "pipeline_id": "pl1", "build_number": 12,
            "status": status, "trigger_type": "manual", "config_snapshot": {},
            "queued_at": 0, "created_at": 0, "updated_at": updated_at,
        })
    }

    fn typed(status: &str, outcome: Option<BuildReleaseOutcome>) -> Build {
        let mut build: Build = serde_json::from_value(build(status, 0)).unwrap();
        build.release_outcome = outcome;
        build
    }

    fn wait(store: bool) -> WaitForBuild {
        WaitForBuild {
            build_id: "b1".parse().unwrap(),
            store,
            timeout_seconds: None,
        }
    }

    async fn run(op: &WaitForBuild, api: &Script, longest: Option<u64>) -> (Waited, Vec<String>) {
        let told = Mutex::new(Vec::new());
        let cx = Cx {
            api,
            longest_wait: longest.map(Duration::from_secs),
            poll: Duration::from_secs(10),
            here: None,
            report: &|_, text| {
                told.lock().unwrap().push(text.to_string());
                Ok(())
            },
        };
        let out = op.run(&cx).await.unwrap();
        (out, told.into_inner().unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn it_holds_a_request_until_the_build_changes() {
        let api = Script::new(vec![
            build("queued", 1),
            build("running", 2),
            build("succeeded", 3),
        ]);
        let started = Instant::now();
        let (out, told) = run(&wait(false), &api, None).await;
        assert!(matches!(out, Waited::Settled { .. }));
        // Every answer was a change, so there was nothing to pause for.
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(
            told,
            [
                "Build #12 queued",
                "Build #12 running",
                "Build #12 succeeded"
            ]
        );
        assert_eq!(
            *api.asked.lock().unwrap(),
            [
                "/v1/builds/b1",
                "/v1/builds/b1?wait=50&since_updated_at=1",
                "/v1/builds/b1?wait=50&since_updated_at=2",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_error_or_two_does_not_end_the_wait() {
        // As a busy daemon answered 500 once, nine minutes into a build. The
        // wait looks the build up one way while it follows the live log, and
        // another way without a log to follow.
        for log_is_open in [false, true] {
            let api = Script::new(vec![
                build("running", 1),
                Value::Null,
                Value::Null,
                build("succeeded", 2),
            ]);
            if log_is_open {
                let quiet = || ServerEvent {
                    event: "quiet".into(),
                    data: String::new(),
                    id: None,
                };
                *api.events.lock().unwrap() = [[quiet(), quiet(), quiet()].into()].into();
            }
            let (out, _) = run(&wait(false), &api, None).await;
            assert!(matches!(out, Waited::Settled { .. }));
        }

        // Errors that are far apart are never "in a row", with or without a
        // log to follow.
        for log_is_open in [false, true] {
            let mut answers = Vec::new();
            for change in 1..=(MISSES_ALLOWED as i64 + 1) {
                answers.extend([build("running", change), Value::Null]);
            }
            answers.push(build("succeeded", 99));
            let api = Script::new(answers);
            if log_is_open {
                let quiet = |_| ServerEvent {
                    event: "quiet".into(),
                    data: String::new(),
                    id: None,
                };
                *api.events.lock().unwrap() = [(0..40).map(quiet).collect()].into();
            }
            let (out, _) = run(&wait(false), &api, None).await;
            assert!(matches!(out, Waited::Settled { .. }), "{log_is_open}");
        }

        // A server that stays down is still an error.
        let mut misses = 0;
        let mut down = OpError::new("store_error", "down");
        down.status = Some(503);
        assert!((0..MISSES_ALLOWED).all(|_| passes(&down, &mut misses)));
        assert!(!passes(&down, &mut misses));
        let mut missing = OpError::new("not_found", "Build not found");
        missing.status = Some(404);
        assert!(!passes(&missing, &mut 0));
    }

    #[tokio::test(start_paused = true)]
    async fn it_stops_when_the_time_is_up() {
        let api = Script::new(vec![build("running", 1)]);
        let started = Instant::now();
        let op = WaitForBuild {
            timeout_seconds: Some(600),
            ..wait(false)
        };
        let (out, _) = run(&op, &api, Some(45)).await;
        assert_eq!(started.elapsed(), Duration::from_secs(45));
        // A daemon that does not hold requests is not asked in a tight loop.
        assert_eq!(api.asked.lock().unwrap().len(), 6);
        assert_eq!(op.failure(&out).unwrap().code, "still_going");
        let view = op.view(out);
        assert!(!view.done);
        assert_eq!(view.next_check_seconds, Some(15));
    }

    #[tokio::test(start_paused = true)]
    async fn it_tells_steps_from_the_live_log() {
        let api = Script::new(vec![
            build("running", 1),
            build("running", 2),
            build("succeeded", 3),
        ]);
        let log = |sequence: i64, content: &str| ServerEvent {
            event: "log".into(),
            data: json!({"sequence": sequence, "stream": "stdout", "content": content}).to_string(),
            id: None,
        };
        // The daemon ends the first stream before the build does.
        let ended = ServerEvent {
            event: "done".into(),
            data: "authorization_ended".into(),
            id: None,
        };
        *api.events.lock().unwrap() = [
            VecDeque::from([
                log(
                    1,
                    "[oore-step] {\"event\":\"start\",\"name\":\"Build\"}\nCompiling",
                ),
                ended,
            ]),
            VecDeque::from([log(
                2,
                "[oore-step] {\"event\":\"end\",\"name\":\"Build\",\"status\":\"succeeded\"}",
            )]),
        ]
        .into();
        let (_, told) = run(&wait(false), &api, None).await;
        assert_eq!(
            told,
            [
                "Build #12 running",
                "  Build started",
                "  Build succeeded",
                "Build #12 succeeded"
            ]
        );
    }

    #[test]
    fn it_follows_the_build_then_the_store_when_asked() {
        use BuildReleaseOutcome::{InReview, Live, Rejected};
        let exit = |store, build| {
            wait(store)
                .failure(&Waited::Settled { build })
                .map(|f| f.exit)
        };
        assert!(!wait(false).is_done(&typed("running", None)));

        let in_review = typed("succeeded", Some(InReview));
        assert_eq!(headline(&in_review), "Build #12 succeeded, in store review");
        assert!(wait(false).is_done(&in_review));
        assert!(!wait(true).is_done(&in_review));
        assert_eq!(exit(false, in_review), None);

        let live = typed("succeeded", Some(Live));
        assert!(wait(true).is_done(&live));
        assert_eq!(exit(true, live), None);

        let rejected = typed("succeeded", Some(Rejected));
        assert!(wait(true).is_done(&rejected));
        assert_eq!(exit(true, rejected.clone()), Some(3));
        assert_eq!(exit(false, rejected), None);

        let timed_out = typed("timed_out", None);
        assert_eq!(headline(&timed_out), "Build #12 timed out");
        assert!(wait(true).is_done(&timed_out));
        assert_eq!(exit(true, timed_out), Some(1));

        // A build with no store release has nothing to wait for.
        assert!(wait(true).is_done(&typed("succeeded", None)));
    }
}
