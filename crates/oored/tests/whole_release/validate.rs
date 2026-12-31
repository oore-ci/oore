//! `oore pipeline validate --app` says before a build what the runner would
//! find out during one.

use serde_json::json;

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
