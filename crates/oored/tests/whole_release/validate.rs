//! `oore pipeline validate --app` says before a build what the runner would
//! find out during one.

use reqwest::Method;
use serde_json::{Value, json};

use crate::api::{Api, App, Pipeline};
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
        .put(
            &path,
            json!({ "android_identity_id": key, "approval_required": true }),
        )
        .await;
    let file = repo.path.join(".oore.yaml");
    let args = ["pipeline", "validate", file.to_str().unwrap(), "--app"];
    let more = [&app.id, "--pipeline", &pipeline.id, "--token"];
    let args = [&args[..], &more, &[owner.token().unwrap()]].concat();
    let output = oore.run_oore_cli("cli", &args).await;
    let start = json!({ "pipeline_id": pipeline.id });
    let builds = format!("/v1/projects/{}/builds", app.id);
    let (status, answer) = owner.send(Method::POST, &builds, Some(&start)).await;
    assert_eq!(status, 201, "{answer}");
    assert_eq!(answer["build"]["approval"]["state"], "pending", "{answer}");
    assert!(output.status.success());
}

/// An upload that names no account takes the pipeline's saved one, else the
/// app's. With neither, the build would only fail once it publishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_google_play_upload_without_an_account_fails_validation_and_the_build() {
    const NO_ACCOUNT: &str = "the app has no Google Play account connected";
    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;
    oore.start_runner(&owner, "builder-1").await;
    let yaml = "version: 2\nworkflows:\n  file:\n    targets:\n      android: { build: sh build.sh, \
                artifacts: ['out/*.txt'], publish: { play: { track: internal } } }\n  track:\n    \
                targets:\n      android: { build: sh build.sh, artifacts: ['out/*.txt'], \
                publish: { environment: beta } }\n";
    let script = b"mkdir -p out\necho done > out/app.txt\n";
    let repo = Repo::create(
        oore.new_dir("repo"),
        &[(".oore.yaml", yaml.as_bytes()), ("build.sh", script)],
    );
    let app = owner.create_app("Demo", &repo.path).await;
    let track =
        json!({ "key": "beta", "name": "Beta", "store": "google_play", "track": "internal" });
    owner
        .post(&format!("/v1/projects/{}/environments", app.id), track)
        .await;
    let file = repo.path.join(".oore.yaml");
    let file = file.to_str().unwrap();
    let check = async |more: &[&str]| {
        let args = ["pipeline", "validate", file, "--app", app.id.as_str()];
        let token = ["--token", owner.token().unwrap()];
        let output = oore
            .run_oore_cli("cli", &[&args[..], &token, more].concat())
            .await;
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), said)
    };
    let build_log = async |pipeline: &Pipeline| {
        let queued = owner.start_build(&app, pipeline).await;
        let build = owner.wait_for_build_to_end(&queued.id).await;
        assert_eq!(build.status, "failed");
        owner.build_log(&build.id).await.join("\n")
    };

    let mut pipelines = Vec::new();
    for (workflow, refusal) in [
        ("file", "names no Google Play service account"),
        ("track", "Oore sent no Google Play settings"),
    ] {
        let pipeline = owner.create_pipeline(&app, workflow, ".oore.yaml").await;
        let picks = json!({ "workflow": workflow });
        let path = format!("/v1/pipelines/{}", pipeline.id);
        owner.send(Method::PATCH, &path, Some(&picks)).await;
        let (valid, said) = check(&["--pipeline", &pipeline.id]).await;
        assert!(!valid && said.contains(NO_ACCOUNT), "{said}");
        let log = build_log(&pipeline).await;
        assert!(log.contains(refusal), "{log}");
        pipelines.push(pipeline);
    }
    let (valid, said) = check(&[]).await;
    assert!(!valid && said.contains(NO_ACCOUNT), "{said}");

    // Pipelines from before the file could publish keep their own account,
    // which the API no longer sets.
    owner.create_app_secret(&app, "OLD_KEY", "{}").await;
    let database = format!("sqlite://{}", oore.data_dir().join("oore.db").display());
    let database = sqlx::SqlitePool::connect(&database).await.unwrap();
    sqlx::query(
        "INSERT INTO pipeline_publish_targets \
           (id, pipeline_id, store, enabled, config, created_at, updated_at) \
         VALUES ('own', ?1, 'google_play', 1, ?2, 0, 0)",
    )
    .bind(&pipelines[0].id)
    .bind(r#"{"enabled":true,"service_account_secret":"OLD_KEY","track":"internal"}"#)
    .execute(&database)
    .await
    .unwrap();
    let (valid, said) = check(&["--pipeline", &pipelines[0].id]).await;
    assert!(valid, "{said}");
    let log = build_log(&pipelines[0]).await;
    assert!(
        !log.contains("names no Google Play service account"),
        "{log}"
    );
    let (valid, said) = check(&["--pipeline", &pipelines[1].id]).await;
    assert!(!valid && said.contains(NO_ACCOUNT), "{said}");
    // Which pipeline runs the file is not known, so it is not refused.
    let (valid, said) = check(&[]).await;
    assert!(valid && said.contains("of their own: file."), "{said}");

    // The app is connected with a key that only this pipeline holds.
    let stores = format!("/v1/projects/{}/stores/google-play", app.id);
    owner
        .put(&stores, json!({ "service_account_secret": "HELD" }))
        .await;
    let (valid, said) = check(&["--pipeline", &pipelines[1].id]).await;
    assert!(!valid && said.contains("the key 'HELD'"), "{said}");
    let secrets = format!("/v1/pipelines/{}/secrets", pipelines[1].id);
    owner
        .post(&secrets, json!({ "name": "HELD", "value": "{}" }))
        .await;
    let (valid, said) = check(&["--pipeline", &pipelines[1].id]).await;
    assert!(valid, "{said}");

    owner
        .connect_google_play(&app, "PLAY_KEY", "{}", "com.example.demo")
        .await;
    let (valid, said) = check(&["--pipeline", &pipelines[1].id]).await;
    assert!(valid && !said.contains(NO_ACCOUNT), "{said}");
}

/// What validation says of an upload is what the build finds, for a saved
/// account whose key is gone and for the App Store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accounts_that_cannot_upload_are_named_before_the_build() {
    // With a stand-in set, a runner labelled as a Mac builds iOS anywhere.
    let nowhere = "http://127.0.0.1:9".to_string();
    let oore = Oore::start_with(&[("OORE_STAND_IN_APP_STORE_CONNECT", nowhere)]).await;
    let owner = oore.sign_in_owner().await;
    let runner = oore.start_runner(&owner, "builder-1").await;
    let labels = json!({ "custom_labels": ["macos"] });
    let runner = format!("/v1/runners/{}", runner.id);
    owner.send(Method::PATCH, &runner, Some(&labels)).await;
    let yaml = "version: 2\nworkflows:\n  plain:\n    targets:\n      \
                android: { build: sh build.sh, artifacts: ['out/*.txt'] }\n  play:\n    targets:\n      \
                android: { build: sh build.sh, artifacts: ['out/*.txt'], publish: { play: { track: internal } } }\n  \
                ios:\n    targets:\n      ios: { build: sh build.sh, artifacts: ['out/*.txt'], \
                publish: { app_store: { destination: testflight } } }\n";
    let script = b"mkdir -p out\necho done > out/app.txt\n";
    let repo = Repo::create(
        oore.new_dir("repo"),
        &[(".oore.yaml", yaml.as_bytes()), ("build.sh", script)],
    );
    let app = owner.create_app("Demo", &repo.path).await;
    let file = repo.path.join(".oore.yaml");
    let file = file.to_str().unwrap();
    let check = async |pipeline: &str| {
        let args = ["pipeline", "validate", file, "--app", app.id.as_str()];
        let more = ["--pipeline", pipeline, "--token", owner.token().unwrap()];
        let output = oore.run_oore_cli("cli", &[&args[..], &more].concat()).await;
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), said)
    };
    let start = async |pipeline: &str| {
        let builds = format!("/v1/projects/{}/builds", app.id);
        let pipeline = json!({ "pipeline_id": pipeline });
        owner.send(Method::POST, &builds, Some(&pipeline)).await.1
    };
    let database = format!("sqlite://{}", oore.data_dir().join("oore.db").display());
    let database = sqlx::SqlitePool::connect(&database).await.unwrap();

    for (workflow, uploads) in [("plain", false), ("play", true)] {
        let pipeline = owner.create_pipeline(&app, workflow, ".oore.yaml").await;
        let picks = json!({ "workflow": workflow });
        let path = format!("/v1/pipelines/{}", pipeline.id);
        owner.send(Method::PATCH, &path, Some(&picks)).await;
        sqlx::query(
            "INSERT INTO pipeline_publish_targets \
               (id, pipeline_id, store, enabled, config, created_at, updated_at) \
             VALUES (?1, ?1, 'google_play', 1, ?2, 0, 0)",
        )
        .bind(&pipeline.id)
        .bind(r#"{"enabled":true,"service_account_secret":"GONE_KEY","track":"internal"}"#)
        .execute(&database)
        .await
        .unwrap();
        let refused = start(&pipeline.id).await;
        assert_eq!(refused["code"], "publish_secret_missing", "{refused}");
        let (valid, said) = check(&pipeline.id).await;
        assert!(said.contains("refuses to start"), "{said}");
        // Oore does not say whether the saved upload is on, so without an
        // upload in the file this is a warning.
        assert_eq!(valid, !uploads, "{said}");
        let secrets = match uploads {
            false => format!("{path}/secrets"),
            true => "/v1/secrets".to_string(),
        };
        let key = json!({ "name": "GONE_KEY", "value": "{}" });
        owner.post(&secrets, key).await;
        let (valid, said) = check(&pipeline.id).await;
        assert!(valid && !said.contains("refuses to start"), "{said}");
        let accepted = start(&pipeline.id).await;
        assert!(accepted["build"]["id"].is_string(), "{accepted}");
    }

    let pipeline = owner.create_pipeline(&app, "ios", ".oore.yaml").await;
    let refused = start(&pipeline.id).await;
    assert_eq!(refused["code"], "invalid_workflow", "{refused}");
    let (_, said) = check(&pipeline.id).await;
    assert!(said.contains("must name one"), "{said}");
    let path = format!("/v1/pipelines/{}", pipeline.id);
    let picks = json!({ "workflow": "ios", "execution_config": { "platforms": ["ios"] } });
    owner.send(Method::PATCH, &path, Some(&picks)).await;
    let (valid, said) = check(&pipeline.id).await;
    assert!(!valid && !said.contains("must name one"), "{said}");
    assert!(
        said.contains("no App Store Connect account connected"),
        "{said}"
    );
    // Uploads that the only pipeline turns off need no account.
    let off = json!({ "publish_enabled": false });
    let settings = format!("{path}/workflow-settings/ios");
    let everywhere = ["pipeline", "validate", file, "--app", app.id.as_str()];
    let everywhere = [&everywhere[..], &["--token", owner.token().unwrap()]].concat();
    let before = oore.run_oore_cli("cli", &everywhere).await;
    assert!(!before.status.success());
    let (status, answer) = owner.send(Method::PUT, &settings, Some(&off)).await;
    assert!(status.is_success(), "{answer}");
    let after =
        String::from_utf8_lossy(&oore.run_oore_cli("cli", &everywhere).await.stderr).into_owned();
    assert!(
        after.contains("turn the workflow's uploads off: ios"),
        "{after}"
    );
    assert!(!after.contains("workflows.ios.targets.ios.publish.app_store has no account to upload with: the app has no App Store Connect account connected; connect"), "{after}");
    owner.send(Method::PUT, &settings, Some(&json!({}))).await;
    let started = start(&pipeline.id).await;
    let id = started["build"]["id"].as_str().expect("the build starts");
    let build = owner.wait_for_build_to_end(id).await;
    assert_eq!(build.status, "failed");
    let log = owner.build_log(id).await.join("\n");
    assert!(log.contains("no App Store Connect API key"), "{log}");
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
