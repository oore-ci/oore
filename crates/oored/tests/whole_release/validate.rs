//! `oore pipeline validate --app` says before a build what the runner would
//! find out during one.

use reqwest::Method;
use serde_json::{Value, json};

use crate::api::{Api, App};
use crate::fixtures::{Repo, android_pipeline};
use crate::harness::Oore;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_the_app_lacks_fails_validation_and_the_build() {
    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;
    oore.start_runner(&owner, "builder-1").await;
    let script = "test -n '${{ secrets.STORE_TOKEN }}'\ntest -n \"$FEED\"\nmkdir -p out\necho done > out/app.txt";
    let yaml = format!(
        "{}env:\n  FEED: ${{{{ secrets.FEED_URL }}}}\n",
        android_pipeline(script, "out/*.txt", "")
    );
    let repo = Repo::create(oore.new_dir("repo"), &[(".oore.yaml", yaml.as_bytes())]);
    let app = owner.create_app("Demo", &repo.path).await;
    let pipeline = owner.create_pipeline(&app, "main", ".oore.yaml").await;
    let file = repo.path.join(".oore.yaml");
    let file = file.to_str().unwrap();
    let token = owner.token().unwrap();
    let check = async |more: &[&str]| {
        let mut args = vec!["pipeline", "validate", file, "--token", token];
        args.extend(["--app", app.id.as_str()]);
        args.extend(more);
        let output = oore.run_oore_cli("cli", &args).await;
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8_lossy(&said).into_owned();
        (output.status.success(), said)
    };

    let (valid, said) = check(&[]).await;
    assert!(!valid, "{said}");
    assert!(said.contains("STORE_TOKEN"), "{said}");
    assert!(said.contains("env.FEED names secret 'FEED_URL'"), "{said}");
    let queued = owner.start_build(&app, &pipeline).await;
    let build = owner.wait_for_build_to_end(&queued.id).await;
    assert_eq!(build.status, "failed");

    // One secret on the app, one only this pipeline can use.
    owner.create_app_secret(&app, "STORE_TOKEN", "s3cret").await;
    owner
        .post(
            &format!("/v1/pipelines/{}/secrets", pipeline.id),
            json!({ "name": "FEED_URL", "value": "https://feed.example.test" }),
        )
        .await;
    let (valid, said) = check(&[]).await;
    assert!(!valid && !said.contains("STORE_TOKEN"), "{said}");
    let (valid, said) = check(&["--pipeline", &pipeline.id]).await;
    assert!(valid, "{said}");
    assert!(said.contains("2 secrets"), "{said}");
    assert!(!said.contains("s3cret"), "{said}");
    let queued = owner.start_build(&app, &pipeline).await;
    owner.wait_for_build_to_succeed(&queued.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_answers_only_for_the_workflow_it_picks() {
    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;
    let yaml = "version: 2\ntargets:\n  android:\n    build: ./build.sh\n    artifacts: ['out/*.txt']\n\
                workflows:\n  qa:\n    env:\n      FEED: ${{ secrets.QA_ONLY }}\n  \
                release:\n    env:\n      FEED: ${{ secrets.RELEASE_ONLY }}\n";
    let repo = Repo::create(oore.new_dir("repo"), &[(".oore.yaml", yaml.as_bytes())]);
    let app = owner.create_app("Demo", &repo.path).await;
    let mut pipelines = Vec::new();
    for (workflow, secret) in [("qa", "QA_ONLY"), ("release", "WRONG_NAME")] {
        let pipeline = owner.create_pipeline(&app, workflow, ".oore.yaml").await;
        let path = format!("/v1/pipelines/{}", pipeline.id);
        let (status, answer) = owner
            .send(Method::PATCH, &path, Some(&json!({ "workflow": workflow })))
            .await;
        assert_eq!(status, 200, "{answer}");
        let secret = json!({ "name": secret, "value": "x" });
        owner.post(&format!("{path}/secrets"), secret).await;
        pipelines.push(pipeline.id);
    }
    let file = repo.path.join(".oore.yaml");
    let check = async |pipeline: &str| {
        let file = file.to_str().unwrap();
        let token = owner.token().unwrap();
        let args = ["pipeline", "validate", file, "--token", token];
        let named = ["--app", app.id.as_str(), "--pipeline", pipeline];
        let output = oore
            .run_oore_cli("cli", &[&args[..], &named].concat())
            .await;
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), said)
    };

    let (valid, said) = check(&pipelines[0]).await;
    assert!(valid, "{said}");
    let (valid, said) = check(&pipelines[1]).await;
    assert!(!valid, "{said}");
    assert!(said.contains("RELEASE_ONLY"), "{said}");
    assert!(!said.contains("QA_ONLY"), "{said}");
}

/// The settings a pipeline keeps for a workflow go before the file when a
/// build is created. Validation has to say what starting the build says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validation_and_the_build_agree_on_the_pipelines_workflow_settings() {
    const FILE: &str = "version: 2
workflows:
  signs:
    signing: { android: gone-key }
    targets:
      android: { build: sh build.sh, artifacts: ['out/*.txt'] }
  unbuilt:
    signing: { android: gone-key }
    targets:
      ios: { build: sh build.sh, artifacts: ['out/*.txt'] }
  uploads:
    targets:
      android:
        build: sh build.sh
        artifacts: ['out/*.txt']
        publish: { play: { track: internal, service_account: GONE_ACCOUNT } }
";
    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;
    oore.start_runner(&owner, "builder-1").await;
    let script = b"#!/bin/sh\nmkdir -p out\necho done > out/app.txt\n";
    let repo = Repo::create(
        oore.new_dir("repo"),
        &[(".oore.yaml", FILE.as_bytes()), ("build.sh", script)],
    );
    let app = owner.create_app("Demo", &repo.path).await;
    let key = add_keystore(&owner, &app).await;
    let file = repo.path.join(".oore.yaml");
    let file = file.to_str().unwrap();

    // Whether the check passes for a pipeline that picks `workflow`, what it
    // says, and the pipeline's build when it is accepted.
    let ask = async |workflow: &str, settings: Value| {
        let name = format!("{workflow} {settings}");
        let pipeline = owner.create_pipeline(&app, &name, ".oore.yaml").await;
        let path = format!("/v1/pipelines/{}", pipeline.id);
        let picks = json!({ "workflow": workflow });
        let (status, answer) = owner.send(Method::PATCH, &path, Some(&picks)).await;
        assert_eq!(status, 200, "{answer}");
        owner
            .put(&format!("{path}/workflow-settings/{workflow}"), settings)
            .await;
        let args = ["pipeline", "validate", file, "--app", app.id.as_str()];
        let more = [
            "--pipeline",
            &pipeline.id,
            "--token",
            owner.token().unwrap(),
        ];
        let output = oore.run_oore_cli("cli", &[&args[..], &more].concat()).await;
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        let start = json!({ "pipeline_id": pipeline.id });
        let builds = format!("/v1/projects/{}/builds", app.id);
        let (status, answer) = owner.send(Method::POST, &builds, Some(&start)).await;
        let build = match status.as_u16() {
            201 => Some(answer["build"]["id"].as_str().unwrap().to_string()),
            _ => {
                assert_eq!(answer["code"], "invalid_signing", "{status} {answer}");
                None
            }
        };
        (output.status.success(), said, build)
    };

    // The file's own name counts until the pipeline picks another key, also
    // for a platform the workflow does not build.
    for workflow in ["signs", "unbuilt"] {
        let (valid, said, build) = ask(workflow, json!({})).await;
        assert!(!valid && build.is_none(), "{workflow}: {said}");
        assert!(said.contains("gone-key"), "{said}");
        let (valid, said, build) = ask(workflow, json!({ "android_identity_id": key })).await;
        assert!(valid && build.is_some(), "{workflow}: {said}");
    }

    // Without uploads the account they would use is not needed.
    let (valid, said, build) = ask("uploads", json!({})).await;
    assert!(!valid, "{said}");
    assert!(said.contains("GONE_ACCOUNT"), "{said}");
    let build = owner.wait_for_build_to_end(&build.unwrap()).await;
    assert_eq!(build.status, "failed");
    let log = owner.build_log(&build.id).await.join("\n");
    assert!(log.contains("GONE_ACCOUNT"), "{log}");
    let (valid, said, build) = ask("uploads", json!({ "publish_enabled": false })).await;
    assert!(valid, "{said}");
    owner.wait_for_build_to_succeed(&build.unwrap()).await;
}

/// The verdict is the build's also when the pipeline picks no workflow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_that_picks_no_workflow_gets_the_verdict_of_its_build() {
    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;
    let yaml = "version: 2\nworkflows:\n  only:\n    signing: { android: gone-key }\n    \
                targets:\n      android: { build: sh build.sh, artifacts: ['out/*.txt'] }\n";
    let repo = Repo::create(oore.new_dir("repo"), &[(".oore.yaml", yaml.as_bytes())]);
    let app = owner.create_app("Demo", &repo.path).await;
    let key = add_keystore(&owner, &app).await;
    let pipeline = owner.create_pipeline(&app, "main", ".oore.yaml").await;
    let path = format!("/v1/pipelines/{}/workflow-settings/only", pipeline.id);
    owner
        .put(&path, json!({ "android_identity_id": key }))
        .await;
    let file = repo.path.join(".oore.yaml");
    let args = ["pipeline", "validate", file.to_str().unwrap(), "--app"];
    let more = [&app.id, "--pipeline", &pipeline.id, "--token"];
    let args = [&args[..], &more, &[owner.token().unwrap()]].concat();
    let output = oore.run_oore_cli("cli", &args).await;
    let start = json!({ "pipeline_id": pipeline.id });
    let builds = format!("/v1/projects/{}/builds", app.id);
    let (status, answer) = owner.send(Method::POST, &builds, Some(&start)).await;
    assert_eq!(answer["code"], "invalid_signing", "{status} {answer}");
    assert!(!output.status.success());
}

/// Stores a keystore for the app, and returns its ID.
async fn add_keystore(owner: &Api, app: &App) -> Value {
    let key = json!({ "name": "real-key", "kind": "android_keystore", "android": {
        "keystore_filename": "upload.jks", "keystore_base64": "S0VZLUE=",
        "store_password": "pw", "key_alias": "upload", "key_password": "pw",
    } });
    let path = format!("/v1/projects/{}/signing-identities", app.id);
    owner.post(&path, key).await["identity"]["id"].clone()
}
