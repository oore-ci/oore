//! A build queued before any runner has joined.

use oore_fakes::google::Google;

use crate::common::{google_knows_the_app, oore_with_a_pipeline_and_no_runner};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_queued_before_any_runner_joined_is_built_when_a_linux_runner_joins() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    let setup = oore_with_a_pipeline_and_no_runner(&google, "track: internal").await;
    let owner = &setup.owner;

    let queued = owner.start_build(&setup.app, &setup.pipeline).await;
    setup.oore.start_runner(owner, "builder-1").await;

    let build = owner.wait_for_build_to_succeed(&queued.id).await;
    assert_eq!(owner.releases_of_build(&build.id).await.len(), 1);
}
