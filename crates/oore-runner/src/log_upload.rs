//! Delivers a build's log lines to the backend.
//!
//! Lines go into a queue that one background task per build empties, so
//! neither a slow network nor a backend restart holds back the command that
//! prints them. A line leaves the queue only once the backend has stored or
//! refused it. Sending a line twice is safe: the backend keeps the first copy
//! of each sequence number.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::{CONTROL_REQUEST_TIMEOUT, RunnerJob, runner_response_is_terminal};

/// Longest a line waits for others to share its request, unless
/// `EAGER_LINES` have gathered before.
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const EAGER_LINES: usize = 50;
/// Limits of one request. The backend takes 2 MB; staying well below also
/// passes the usual 1 MB limit of a reverse proxy.
const MAX_BATCH_LINES: usize = 500;
const MAX_BATCH_BYTES: usize = 512 * 1024;
/// How much slower than the quickest request one may be before the backend
/// counts as busy.
const BUSY_DELAY: Duration = Duration::from_millis(25);
const MAX_BUSY_PAUSE: Duration = Duration::from_secs(1);
/// The backend cuts each stored line to this many bytes, so the rest of a
/// longer line is not worth sending.
const MAX_LINE_BYTES: usize = 4096;
/// The backend keeps the first 1,000 lines of a build and the latest of
/// 10,000. A full queue drops only lines the backend would drop as well: it
/// keeps those first lines, the lines already sent once, and at least 9,000 of
/// the newest. At most about 50 MB, for a queue full of 4 KB lines.
const HEAD_LINES: i64 = 1_000;
const MAX_QUEUED_LINES: usize = 12_000;
/// Lines dropped at a time, so a flood of output does not shift the queue for
/// every line.
const DROP_LINES: usize = 500;
/// How often in a row the backend has to answer that it could not store lines
/// before the last ones are given up. Reached 3.5 seconds after a first
/// failure; the check and one more attempt take it to 7.5 seconds.
const FINISH_FAILURES: u32 = 4;
/// How long the last lines of a build may make no progress before the runner
/// checks whether the backend is there at all. Longer than half a request
/// that has to time out first.
const FINISH_ROUND: Duration = Duration::from_secs(20);
const FIRST_RETRY_DELAY: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 500 });
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(serde::Serialize)]
struct Line {
    sequence: i64,
    content: String,
    stream: &'static str,
    /// Stands in for lines the backend refused.
    #[serde(skip)]
    refusal: bool,
}

#[derive(Default)]
struct Queue {
    lines: VecDeque<Line>,
    next_sequence: i64,
    /// Lines below this sequence were sent at least once. The backend may have
    /// them, so they stay as they are until it answers.
    attempted: i64,
    /// Send without waiting for more lines, until the queue is empty.
    urgent: bool,
    /// Requests in a row the backend answered with a server error.
    failures: u32,
}

/// How many lines a request may carry. The backend stores each request in one
/// transaction, so while many builds print a lot at once, large requests keep
/// its other writers waiting. Requests grow while the backend answers quickly,
/// which makes up for a slow network, and start small again once it is busy.
struct Pace {
    limit: usize,
    quickest: Duration,
}

impl Pace {
    fn new() -> Self {
        Self {
            limit: EAGER_LINES,
            quickest: Duration::MAX,
        }
    }

    /// Notes how long the last request took. Returns how long to leave a busy
    /// backend alone.
    fn stored_in(&mut self, elapsed: Duration) -> Duration {
        self.quickest = self.quickest.min(elapsed);
        let extra = elapsed - self.quickest;
        if extra <= BUSY_DELAY {
            self.limit = (self.limit * 2).min(MAX_BATCH_LINES);
            Duration::ZERO
        } else {
            self.limit = EAGER_LINES;
            extra.min(MAX_BUSY_PAUSE)
        }
    }

    fn halve(&mut self, sent: usize) {
        self.limit = (sent / 2).max(EAGER_LINES);
    }
}

struct Batch {
    body: String,
    lines: usize,
}

impl Queue {
    fn push(&mut self, mut content: String, stream: &'static str) {
        content.truncate(content.floor_char_boundary(MAX_LINE_BYTES));
        self.lines.push_back(Line {
            sequence: self.next_sequence,
            content,
            stream,
            refusal: false,
        });
        self.next_sequence += 1;
        if self.lines.len() >= MAX_QUEUED_LINES + DROP_LINES {
            self.drop_oldest();
        }
    }

    /// Replaces the oldest lines that may go with one that says how many are
    /// missing. An earlier such line, if still queued, is the first to be
    /// replaced, so the count covers the whole gap.
    fn drop_oldest(&mut self) {
        let keep_below = self.attempted.max(HEAD_LINES);
        let first = self
            .lines
            .partition_point(|line| line.sequence < keep_below);
        self.lines.drain(first + 1..first + 1 + DROP_LINES);
        let missing = self.lines[first + 1].sequence - self.lines[first].sequence;
        let gap = &mut self.lines[first];
        gap.stream = "stderr";
        gap.content = format!(
            "[oore] {missing} log lines omitted. The build printed them faster than the backend took them."
        );
    }

    /// The next request: up to `limit` lines from the front of the queue.
    fn batch(&mut self, limit: usize) -> Batch {
        let mut body = String::from(r#"{"chunks":["#);
        let mut lines = 0;
        for line in self.lines.iter().take(limit) {
            let line = serde_json::to_string(line).expect("a log line is valid JSON");
            if lines > 0 {
                if body.len() + line.len() > MAX_BATCH_BYTES {
                    break;
                }
                body.push(',');
            }
            body.push_str(&line);
            lines += 1;
        }
        body.push_str("]}");
        self.attempted = self
            .attempted
            .max(self.lines[lines - 1].sequence.saturating_add(1));
        Batch { body, lines }
    }

    /// The first `lines` lines are done with.
    fn stored(&mut self, lines: usize) {
        self.lines.drain(..lines);
        self.answered();
    }

    fn refused(&mut self, lines: usize, status: reqwest::StatusCode) {
        let mut refused = self.lines.drain(..lines);
        let first = refused.next().filter(|line| !line.refusal);
        drop(refused);
        if let Some(line) = first {
            self.lines.push_front(Line {
                content: format!(
                    "[oore] {lines} log lines missing: the backend refused them ({status})."
                ),
                stream: "stderr",
                refusal: true,
                ..line
            });
        }
        self.answered();
    }

    fn answered(&mut self) {
        self.failures = 0;
        self.urgent &= !self.lines.is_empty();
    }
}

/// The log of one build on its way to the backend. Dropping it stops the
/// delivery.
#[derive(Default)]
pub(super) struct LogUpload {
    queue: watch::Sender<Queue>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for LogUpload {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// Adds lines to a build's log.
#[derive(Clone)]
pub(super) struct LogWriter(watch::Sender<Queue>);

impl LogWriter {
    pub(super) fn push(&self, content: String, stream: &'static str) {
        self.0.send_modify(|queue| queue.push(content, stream));
    }

    /// Adds a line that does not wait to share a request.
    pub(super) fn push_now(&self, content: String, stream: &'static str) {
        self.0.send_modify(|queue| {
            queue.push(content, stream);
            queue.urgent = true;
        });
    }
}

impl LogUpload {
    /// The writer for `rjob`'s log, with the delivery running.
    pub(super) fn writer(&mut self, rjob: RunnerJob<'_>) -> LogWriter {
        self.task.get_or_insert_with(|| {
            tokio::spawn(deliver(
                self.queue.clone(),
                rjob.client.clone(),
                rjob.url("logs"),
                rjob.config.runner_token.clone(),
            ))
        });
        LogWriter(self.queue.clone())
    }

    /// Waits for the backend to have every line, which it no longer takes once
    /// the build has its final status. An unreachable backend cannot take that
    /// status either, so waiting for it costs nothing until `window` runs out.
    /// One that answers but keeps failing to store the lines is given up on:
    /// it gets one more attempt after a check that it is there, since a restart
    /// makes a proxy answer for it. The delivery goes on in the background, so
    /// this can be called again if the backend does not take the status either.
    pub(super) async fn finish(&self, rjob: RunnerJob<'_>, window: Duration) {
        let deadline = Instant::now() + window;
        let mut stuck = false;
        loop {
            let (next, failures) = (self.next_unsent(), self.queue.borrow().failures);
            let round = deadline.min(Instant::now() + FINISH_ROUND);
            self.queue
                .send_modify(|queue| queue.urgent = !queue.lines.is_empty());
            let mut changes = self.queue.subscribe();
            let settled = changes.wait_for(|queue| {
                queue.lines.is_empty() || queue.failures > failures.max(FINISH_FAILURES - 1)
            });
            let _ = tokio::time::timeout_at(round, settled).await.map(drop);
            if self.unsent() == 0 || Instant::now() >= deadline {
                return;
            }
            let failing = self.next_unsent() == next && backend_answers(rjob).await;
            if failing && stuck {
                return;
            }
            stuck = failing;
        }
    }

    pub(super) fn unsent(&self) -> usize {
        self.queue.borrow().lines.len()
    }

    fn next_unsent(&self) -> Option<i64> {
        self.queue.borrow().lines.front().map(|line| line.sequence)
    }
}

/// Whether the backend answers for this build, whatever it says.
async fn backend_answers(rjob: RunnerJob<'_>) -> bool {
    rjob.get("")
        .timeout(CONTROL_REQUEST_TIMEOUT)
        .send()
        .await
        .is_ok_and(|response| !response.status().is_server_error())
}

/// Whether a refusal is about the build or the runner, not about the lines.
async fn build_is_gone(response: reqwest::Response) -> bool {
    match response.status() {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::NOT_FOUND => true,
        // A proxy in front of the backend may answer 403 as well.
        reqwest::StatusCode::FORBIDDEN => response
            .json::<oore_contract::ApiError>()
            .await
            .is_ok_and(|error| error.code == "runner_mismatch"),
        _ => false,
    }
}

async fn deliver(queue: watch::Sender<Queue>, client: reqwest::Client, url: String, token: String) {
    let mut changes = queue.subscribe();
    let mut last_request: Option<Instant> = None;
    let mut pace = Pace::new();
    let mut retry_delay = FIRST_RETRY_DELAY;
    loop {
        let _ = changes
            .wait_for(|queue| !queue.lines.is_empty())
            .await
            .map(drop);
        if let Some(last_request) = last_request {
            let _ = tokio::time::timeout_at(
                last_request + FLUSH_INTERVAL,
                changes.wait_for(|queue| queue.urgent || queue.lines.len() >= EAGER_LINES),
            )
            .await
            .map(drop);
        }
        let started = Instant::now();
        last_request = Some(started);

        let mut batch = None;
        queue.send_if_modified(|queue| {
            batch = Some(queue.batch(pace.limit));
            false
        });
        let Some(Batch { body, lines }) = batch else {
            continue;
        };
        let answer = client
            .post(&url)
            .bearer_auth(&token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .timeout(CONTROL_REQUEST_TIMEOUT)
            .send()
            .await;
        match answer {
            Ok(response) if response.status().is_success() => {
                let pause = pace.stored_in(started.elapsed());
                retry_delay = FIRST_RETRY_DELAY;
                queue.send_modify(|queue| queue.stored(lines));
                tokio::time::sleep(pause).await;
            }
            Ok(response) if runner_response_is_terminal(response.status()) => {
                let status = response.status();
                if build_is_gone(response).await {
                    queue.send_modify(|queue| queue.stored(queue.lines.len()));
                } else if lines > EAGER_LINES {
                    // Something in these lines may be the reason, or their
                    // size, so give up on as few as possible.
                    pace.halve(lines);
                } else {
                    queue.send_modify(|queue| queue.refused(lines, status));
                }
            }
            answer => {
                if matches!(&answer, Ok(response) if response.status().is_server_error()) {
                    queue.send_modify(|queue| queue.failures += 1);
                }
                // On a very slow connection a smaller request may still fit
                // in the time limit.
                if answer.is_err_and(|error| error.is_timeout()) {
                    pace.halve(lines);
                }
                tokio::time::sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        BuildLogCursor, repository_shell_command, runner_http_client,
        test_support::{self, CapturedRequest, TempDir},
    };
    use super::*;

    fn queue_of(count: i64) -> Queue {
        let mut queue = Queue::default();
        for n in 0..count {
            queue.push(format!("line {n}"), "stdout");
        }
        queue
    }

    fn sent(request: &CapturedRequest) -> Vec<(i64, String)> {
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        body["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|chunk| {
                (
                    chunk["sequence"].as_i64().unwrap(),
                    chunk["content"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    /// Uploads `count` lines to a backend that answers `replies`, then 200.
    async fn upload(count: i64, replies: &'static [(u16, &'static str)]) -> Vec<CapturedRequest> {
        let (url, server) = test_support::mock_http(move |index, _| {
            let (status, body) = replies.get(index).unwrap_or(&(200, "{}"));
            Some((*status, body.to_string()))
        })
        .await;
        let config = test_support::runner_config(&url);
        let client = runner_http_client().unwrap();
        let rjob = RunnerJob::new(&client, &url, &config, "b1", "");
        let mut upload = LogUpload::default();
        let writer = upload.writer(rjob);
        for n in 0..count {
            writer.push(format!("line {n}"), "stdout");
        }
        upload.finish(rjob, Duration::from_secs(60)).await;
        assert!(upload.next_unsent().is_none());
        server.await
    }

    fn numbered(lines: std::ops::Range<i64>) -> Vec<(i64, String)> {
        lines.map(|n| (n, format!("line {n}"))).collect()
    }

    #[tokio::test]
    async fn lines_that_wait_together_share_a_request() {
        let requests = upload(500, &[]).await;
        // Fifty lines each at the least.
        assert!(requests.len() <= 10, "{}", requests.len());
        let lines: Vec<_> = requests.iter().flat_map(sent).collect();
        assert_eq!(lines, numbered(0..500));
    }

    #[tokio::test]
    async fn a_failed_request_is_sent_again_unchanged() {
        // 0 closes the connection without an answer.
        let requests = upload(40, &[(500, "{}"), (0, "")]).await;
        assert_eq!(requests.len(), 3);
        for request in &requests {
            assert_eq!(sent(request), numbered(0..40));
        }
    }

    #[tokio::test]
    async fn a_refused_request_costs_only_its_own_lines() {
        let requests = upload(120, &[(413, "")]).await;
        assert_eq!(sent(&requests[0]), numbered(0..50));
        let stored: Vec<_> = requests[1..].iter().flat_map(sent).collect();
        assert_eq!(stored[0].0, 0);
        assert!(stored[0].1.starts_with("[oore] 50 log lines missing"));
        assert_eq!(stored[1..], numbered(50..120));
    }

    #[tokio::test]
    async fn a_build_that_is_gone_gets_no_more_requests() {
        const GONE: &str = r#"{"code":"runner_mismatch","error":"not yours"}"#;
        assert_eq!(upload(5_000, &[(403, GONE)]).await.len(), 1);
    }

    #[tokio::test]
    async fn lines_of_a_step_and_of_the_runner_keep_their_order() {
        let dir = TempDir::new("oore-runner-test-log-upload");
        let (url, server) = test_support::mock_http(|index, _| {
            Some((if index == 0 { 503 } else { 200 }, "{}".into()))
        })
        .await;
        let config = test_support::runner_config(&url);
        let client = runner_http_client().unwrap();
        let rjob = RunnerJob::new(&client, &url, &config, "b1", "");
        let mut cursor = BuildLogCursor::default();
        let child = repository_shell_command("echo one; echo two", dir.path())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let status = rjob
            .run_and_stream(child, &mut cursor, std::future::pending())
            .await;
        assert!(status.unwrap().success());
        rjob.stdout(&mut cursor, "three").await;
        cursor.upload.finish(rjob, Duration::from_secs(60)).await;
        let requests = server.await;
        let mut stored: Vec<_> = requests[1..].iter().flat_map(sent).collect();
        stored.dedup();
        let expected = ["one", "two", "three"].map(String::from);
        assert_eq!(stored, (0..).zip(expected).collect::<Vec<_>>());
    }

    #[test]
    fn requests_grow_only_while_the_backend_is_quick() {
        let ms = Duration::from_millis;
        let mut pace = Pace::new();
        let mut next = |elapsed| (pace.stored_in(ms(elapsed)), pace.limit);
        assert_eq!(next(150), (ms(0), 100));
        assert_eq!(next(170), (ms(0), 200));
        assert_eq!(next(400), (ms(250), 50));
        assert_eq!(next(9_000), (ms(1_000), 50));
        assert_eq!(next(140), (ms(0), 100));
        pace.halve(500);
        assert_eq!(pace.limit, 250);
        pace.halve(60);
        assert_eq!(pace.limit, 50);
    }

    #[test]
    fn a_full_queue_drops_only_lines_the_backend_would_not_keep() {
        let mut queue = queue_of(11_000);
        queue.stored(HEAD_LINES as usize);
        assert_eq!(queue.batch(MAX_BATCH_LINES).lines, MAX_BATCH_LINES);
        for n in 11_000..50_000 {
            queue.push(format!("line {n}"), "stdout");
        }
        assert!(queue.lines.len() < MAX_QUEUED_LINES + DROP_LINES);
        let gaps: Vec<_> = queue
            .lines
            .iter()
            .zip(queue.lines.iter().skip(1))
            .filter(|(line, next)| next.sequence != line.sequence + 1)
            .collect();
        let [(gap, next)] = gaps.as_slice() else {
            panic!("{} gaps", gaps.len());
        };
        // The lines already sent once are untouched.
        assert_eq!(gap.sequence, HEAD_LINES + MAX_BATCH_LINES as i64);
        assert_eq!(gap.stream, "stderr");
        let missing = next.sequence - gap.sequence;
        assert!(
            gap.content
                .starts_with(&format!("[oore] {missing} log lines omitted"))
        );
        assert!(50_000 - next.sequence >= 9_000);
        for line in queue.lines.iter().filter(|line| line.stream == "stdout") {
            assert_eq!(line.content, format!("line {}", line.sequence));
        }
    }

    #[test]
    fn long_lines_are_cut_like_the_backend_does_and_fill_requests_by_size() {
        let mut queue = queue_of(0);
        for _ in 0..1_000 {
            // Each control character takes six bytes in the request.
            queue.push(format!("a{}é", "\u{1b}".repeat(4_094)), "stdout");
        }
        assert_eq!(queue.lines[0].content.len(), 4_095);
        let batch = queue.batch(MAX_BATCH_LINES);
        assert!(batch.body.len() <= MAX_BATCH_BYTES + 2);
        assert!(batch.lines > 1);
        assert_eq!(queue.attempted, batch.lines as i64);
    }
}
