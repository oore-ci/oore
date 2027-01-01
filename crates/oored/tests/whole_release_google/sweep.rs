//! Every change Oore asks of Google during a release, with the answer lost
//! once: Google did it, and Oore cannot know. Whichever answer is lost, the
//! release must end as it does without a fault, with nothing done twice.

use futures_util::{StreamExt, stream};
use oore_fakes::Fault;
use oore_fakes::google::Google;
use oore_fakes::google::play::Status;
use serde_json::{Value, json};

use crate::common::{
    GoogleApi, PACKAGE, VERSION_CODE, google_knows_the_app, nothing, oore_with_a_release_pipeline,
};

/// How many releases run at a time.
const AT_ONCE: usize = 6;

/// A request by method and path, and how many like it came before.
type Nth = (String, String, u32);

/// Replaces the package and the edit in a path with `*`.
fn shape(path: &str) -> String {
    let mut parts: Vec<&str> = path.split('/').collect();
    let Some(at) = parts.iter().position(|part| *part == "applications") else {
        return path.to_string();
    };
    parts[at + 1] = "*";
    let mut edit = String::new();
    if let Some(id) = parts.get(at + 3) {
        edit = match id.split_once(':') {
            Some((_, verb)) => format!("*:{verb}"),
            None => "*".to_string(),
        };
    }
    if !edit.is_empty() {
        parts[at + 3] = &edit;
    }
    parts.join("/")
}

/// Uploads a build to 10% of production, then raises, halts, resumes and
/// completes it. Returns the release's history and the changes asked for.
async fn run(lost: Option<&Nth>) -> (Vec<(String, String)>, Vec<Nth>) {
    let google = Google::start().await;
    google_knows_the_app(&google);
    let setup = oore_with_a_release_pipeline(&google, "track: production, rollout: 0.1").await;
    google.served.shared.requests.clear();
    if let Some((method, path, before)) = lost {
        let fault = Fault::on(method, path).lose_reply().after(*before).once();
        google.served.shared.faults.plant(fault);
    }
    let (_build, release) = setup.release().await;
    let id = release["id"].as_str().expect("a release id");
    let buttons: [(&str, Value); 4] = [
        ("raise", json!({ "fraction": 0.25 })),
        ("halt", json!({ "reason": "crashes" })),
        ("resume", nothing()),
        ("complete", nothing()),
    ];
    for (action, body) in buttons {
        setup.owner.act_ok(id, action, body).await;
    }

    let release = setup.owner.release(id).await;
    assert_eq!(release["state"], "complete", "{lost:?}: {release}");
    let track = google.play.track(PACKAGE, "production");
    assert_eq!(track.len(), 1, "{lost:?}: {track:?}");
    assert_eq!(track[0].status, Status::Completed, "{lost:?}");
    assert_eq!(track[0].version_codes, [VERSION_CODE], "{lost:?}");
    let commits = google.play.committed_edits(PACKAGE).len();
    assert_eq!(commits, 5, "one for each change; lost: {lost:?}");
    let mut changes: Vec<Nth> = Vec::new();
    for asked in google.served.shared.requests.all() {
        if asked.method == "GET" {
            continue;
        }
        let path = shape(&asked.path);
        let before = changes
            .iter()
            .filter(|(method, other, _)| *method == asked.method && *other == path)
            .count();
        changes.push((asked.method, path, before as u32));
    }
    (setup.owner.history(id).await, changes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_staged_release_survives_every_lost_answer() {
    let (expected, changes) = run(None).await;
    assert!(changes.len() >= 20, "{changes:?}");
    let expected = &expected;
    stream::iter(&changes)
        .for_each_concurrent(AT_ONCE, async |lost| {
            let (history, _) = run(Some(lost)).await;
            assert_eq!(history, *expected, "lost: {lost:?}");
        })
        .await;
}
