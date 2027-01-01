//! The faults a test can plant at any stand-in.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::post;
use oore_fakes::common::{Shared, serve};
use oore_fakes::{Fault, Served};

async fn counter() -> (Served, Arc<AtomicU32>) {
    let done = Arc::new(AtomicU32::new(0));
    let work = done.clone();
    let router = Router::new().route(
        "/work/{id}",
        post(move || {
            work.fetch_add(1, Ordering::SeqCst);
            async { "done" }
        }),
    );
    (serve(router, Shared::default()).await, done)
}

#[tokio::test]
async fn a_planted_refusal_replaces_the_work_for_as_long_as_it_says() {
    let (served, done) = counter().await;
    served.shared.faults.plant(
        Fault::on("POST", "/work/*")
            .reply(503, r#"{"error":"busy"}"#)
            .header("Retry-After", "7")
            .times(2),
    );
    let http = reqwest::Client::new();
    let url = format!("{}/work/1", served.url);
    for _ in 0..2 {
        let refused = http.post(&url).send().await.unwrap();
        assert_eq!(refused.status(), 503);
        assert_eq!(refused.headers()["retry-after"], "7");
    }
    assert_eq!(http.post(&url).send().await.unwrap().status(), 200);
    assert_eq!(done.load(Ordering::SeqCst), 1);
    let statuses: Vec<u16> = served
        .shared
        .requests
        .matching("POST", "/work/*")
        .iter()
        .map(|asked| asked.status)
        .collect();
    assert_eq!(statuses, [503, 503, 200]);
}

#[tokio::test]
async fn a_lost_reply_does_the_work_and_fails_the_caller() {
    let (served, done) = counter().await;
    served
        .shared
        .faults
        .plant(Fault::on("POST", "/work/*").lose_reply().once());
    let http = reqwest::Client::new();
    let url = format!("{}/work/1", served.url);
    let lost = match http.post(&url).send().await {
        Ok(response) => response.text().await.map(|_| ()),
        Err(error) => Err(error),
    };
    assert!(lost.is_err(), "the caller must not get an answer");
    assert_eq!(done.load(Ordering::SeqCst), 1, "the work was done");
    assert_eq!(http.post(&url).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn a_delay_holds_the_answer_back() {
    let (served, _) = counter().await;
    served
        .shared
        .faults
        .plant(Fault::on("*", "*").delay(Duration::from_millis(150)).once());
    let started = Instant::now();
    let http = reqwest::Client::new();
    http.post(format!("{}/work/1", served.url))
        .send()
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(150));
}
