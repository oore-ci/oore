//! A build with no SDK behind it: a repository on this machine, a pipeline
//! file whose build is a shell script, and the real runner.

use serde_json::json;

use crate::fixtures::{Repo, android_pipeline};
use crate::harness::Oore;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_runs_on_the_runner_and_its_log_and_artifact_reach_the_daemon() {
    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;
    oore.start_runner(&owner, "builder-1").await;
    let script = "echo \"built by the whole-release test\"\nmkdir -p out\nprintf 'the payload' > out/app.txt";
    let pipeline_file = android_pipeline(script, "out/*.txt", "");
    let repo = Repo::create(
        oore.new_dir("repo"),
        &[(".oore.yaml", pipeline_file.as_bytes())],
    );
    let commit = repo.commit("say hello", &[("README.md", b"hello\n")]);
    let app = owner.create_app("Demo", &repo.path).await;
    let pipeline = owner.create_pipeline(&app, "main", ".oore.yaml").await;

    let queued = owner.start_build(&app, &pipeline).await;
    let build = owner.wait_for_build_to_succeed(&queued.id).await;

    assert_eq!(build.json["commit_sha"], commit.as_str());
    // A push that comes late counts this build as its own.
    assert_eq!(build.json["config_snapshot"]["like_a_push"], "branch");
    assert_eq!(
        build.steps(),
        [
            ("checkout".to_string(), "succeeded".to_string()),
            ("Build Android".to_string(), "succeeded".to_string()),
            ("artifacts".to_string(), "succeeded".to_string()),
        ]
    );
    let log = owner.build_log(&build.id).await;
    assert!(
        log.iter()
            .any(|line| line == "built by the whole-release test"),
        "the script's output is in the build log: {log:#?}"
    );
    let artifacts = owner.artifacts(&build.id).await;
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].name, "app.txt");
    assert_eq!(artifacts[0].kind, "generic");
    assert_eq!(owner.download(&artifacts[0]).await, b"the payload");

    // Asked for one commit, a build stands for that commit alone, and a
    // rehearsal for none.
    for (asked, like_a_push) in [
        (json!({ "commit_sha": commit }), json!("commit")),
        (json!({ "rehearsal": true }), json!(null)),
    ] {
        let mut request = asked;
        request["pipeline_id"] = json!(pipeline.id);
        let created = owner
            .post(&format!("/v1/projects/{}/builds", app.id), request)
            .await;
        assert_eq!(
            created["build"]["config_snapshot"]["like_a_push"], like_a_push,
            "{created}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_script_fails_the_build_and_names_the_step() {
    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;
    oore.start_runner(&owner, "builder-1").await;
    let pipeline_file = android_pipeline("echo \"about to fail\"\nexit 3", "out/*.txt", "");
    let repo = Repo::create(
        oore.new_dir("repo"),
        &[(".oore.yaml", pipeline_file.as_bytes())],
    );
    let app = owner.create_app("Demo", &repo.path).await;
    let pipeline = owner.create_pipeline(&app, "main", ".oore.yaml").await;

    let queued = owner.start_build(&app, &pipeline).await;
    let build = owner.wait_for_build_to_end(&queued.id).await;

    assert_eq!(build.status, "failed");
    assert_eq!(build.step("Build Android").as_deref(), Some("failed"));
    assert_eq!(
        build.step("artifacts"),
        None,
        "no step runs after the failure"
    );
    assert!(owner.artifacts(&build.id).await.is_empty());
}
