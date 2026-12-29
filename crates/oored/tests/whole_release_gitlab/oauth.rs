//! Connecting GitLab with an OAuth application: the consent page, the
//! tokens that follow, and what happens when renewing them goes wrong.

use std::time::Duration;

use oore_fakes::Fault;
use oore_fakes::gitlab::{Commit, GitLab, Namespace, OauthClient};
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::api::Api;
use crate::harness::{Oore, wait_for};
use crate::lab::{GitLabCalls, Linked, Source, WEB, pipeline_file, start_oore};

/// The page of the web app the browser returns to.
fn settings_page() -> String {
    format!("{WEB}/settings/integrations")
}

/// Registers Oore as an OAuth application in GitLab, as its administrator
/// does, with the callback address Oore's setup page shows.
fn register_application(gitlab: &GitLab) -> OauthClient {
    gitlab.oauth_app(
        &format!("{WEB}/v1/integrations/gitlab/callback"),
        &["api", "read_api", "read_repository"],
    )
}

/// Saves the application in Oore. The source waits for a user's consent.
async fn start(owner: &Api, gitlab: &GitLab, client: &OauthClient) -> Source {
    let body = json!({
        "host_url": gitlab.url(),
        "auth_mode": "oauth_app",
        "client_id": client.client_id,
        "client_secret": client.client_secret,
    });
    let started = owner.post("/v1/integrations/gitlab/start", body).await;
    assert_eq!(started["integration"]["status"], "inactive", "{started}");
    Source {
        id: started["integration"]["id"].as_str().unwrap().to_string(),
    }
}

/// The address of GitLab's consent page for the source.
async fn authorize_url(owner: &Api, source: &Source) -> String {
    let body = json!({ "integration_id": source.id, "redirect_url": settings_page() });
    let answer = owner.post("/v1/integrations/gitlab/authorize", body).await;
    answer["authorize_url"].as_str().unwrap().to_string()
}

/// Opens an address GitLab sent the browser to. The web app's server hands
/// `/v1/...` on to the daemon, so the request goes there. Returns the status,
/// where the browser is sent next, and the page.
async fn browser_opens(oore: &Oore, address: &str) -> (StatusCode, String, String) {
    let on_daemon = address.replacen(WEB, &oore.url, 1);
    let browser = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = browser.get(on_daemon).send().await.unwrap();
    let next = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (
        response.status(),
        next,
        response.text().await.unwrap_or_default(),
    )
}

/// The user approves on GitLab's consent page and the browser comes back.
async fn consent(oore: &Oore, owner: &Api, gitlab: &GitLab, source: &Source, user: u64) {
    let consent_page = authorize_url(owner, source).await;
    let back = gitlab
        .approve(&consent_page, user)
        .expect("GitLab's consent");
    let (status, next, page) = browser_opens(oore, &back).await;
    assert!(status.is_redirection(), "{status}: {page}");
    assert_eq!(
        next,
        format!(
            "{}?gitlab=success&integration_id={}",
            settings_page(),
            source.id
        )
    );
}

/// GitLab with `ada/app`, and an Oore whose source is connected through
/// OAuth as Ada.
async fn connected() -> (GitLab, Oore, Api, Source, u64, u64, String) {
    let gitlab = GitLab::start().await;
    let (oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    let project = gitlab.project(Namespace::User(ada), "app");
    let file = Commit::new("Add the pipeline").put(".oore.yaml", pipeline_file(None));
    let first = gitlab.push(project, "main", file).sha;
    let client = register_application(&gitlab);
    let source = start(&owner, &gitlab, &client).await;
    consent(&oore, &owner, &gitlab, &source, ada).await;
    (gitlab, oore, owner, source, ada, project, first)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_on_gitlab_connects_the_source_and_its_projects_build() {
    let (gitlab, oore, owner, source, ada, project, first) = connected().await;

    // Oore asked for what it needs to read, and no more.
    let consent_page = authorize_url(&owner, &source).await;
    assert!(consent_page.starts_with(&format!("{}/oauth/authorize?", gitlab.url())));
    assert!(
        consent_page.contains("scope=read_api+read_repository"),
        "{consent_page}"
    );
    assert!(consent_page.contains("response_type=code"));
    let connected = owner.source(&source).await;
    assert_eq!(connected["status"], "active");
    assert_eq!(connected["auth_mode"], "oauth_app");
    assert_eq!(owner.repositories(&source).await.len(), 1);
    // It talks to GitLab as OAuth clients do, with a bearer token.
    let listing = gitlab
        .served
        .shared
        .requests
        .matching("GET", "/api/v4/projects");
    let authorization = listing[0].authorization.clone().unwrap_or_default();
    assert!(authorization.starts_with("Bearer "), "{authorization}");

    // A push builds: the runner's Git gets the code with the OAuth token.
    let lab = Linked::link(
        gitlab,
        oore,
        owner,
        source,
        String::new(),
        ada,
        project,
        first,
    )
    .await;
    let (_, build) = lab.build_a_push("Say hello").await;
    assert_eq!(build.status, "succeeded", "{}", build.json);
    assert_eq!(lab.owner.artifacts(&build.id).await.len(), 1);
}

/// Oore asks for `read_api read_repository`. Setting a commit status is a
/// write, which GitLab allows a token with `api` only
/// (<https://docs.gitlab.com/api/oauth2/#authorization-code-flow>,
/// <https://docs.gitlab.com/integration/oauth_provider/#view-all-authorized-applications>):
/// a source connected with OAuth never shows a build on GitLab. Asking for
/// `api` changes what users consent to, so the owner decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "not fixed: the OAuth scope read_api+read_repository cannot post commit statuses \
            (integrations/gitlab.rs gitlab_authorize); \
            https://docs.gitlab.com/api/commits/#set-commit-pipeline-status"]
async fn a_source_connected_with_oauth_shows_its_builds_on_gitlab() {
    let (gitlab, oore, owner, source, ada, project, first) = connected().await;
    let lab = Linked::link(
        gitlab,
        oore,
        owner,
        source,
        String::new(),
        ada,
        project,
        first,
    )
    .await;

    let (sha, build) = lab.build_a_push("Say hello").await;

    assert_eq!(build.status, "succeeded");
    wait_for("Oore to post a status", || async {
        (!lab.status_posts().is_empty()).then_some(())
    })
    .await;
    assert_eq!(lab.status_posts(), [201], "GitLab took the status");
    assert_eq!(lab.shown(&sha).len(), 1);
}

/// What the test above shows today: GitLab refuses, Oore asks once and
/// the source stays healthy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gitlab_refuses_the_status_of_an_oauth_source_and_oore_asks_once() {
    let (gitlab, oore, owner, source, ada, project, first) = connected().await;
    let lab = Linked::link(
        gitlab,
        oore,
        owner,
        source,
        String::new(),
        ada,
        project,
        first,
    )
    .await;

    let (first_sha, _) = lab.build_a_push("One").await;
    let (second_sha, _) = lab.build_a_push("Two").await;

    let requests = &lab.gitlab.served.shared.requests;
    let posts_for = |sha: &str| requests.matching("POST", &format!("*/statuses/{sha}"));
    wait_for("the refusal for the second commit", || async {
        (!posts_for(&second_sha).is_empty()).then_some(())
    })
    .await;
    let first_posts = posts_for(&first_sha);
    assert!((1..=3).contains(&first_posts.len()), "{first_posts:?}");
    assert!(first_posts.iter().all(|asked| asked.status == 403));
    assert!(lab.shown(&first_sha).is_empty());
    assert_eq!(lab.owner.source(&lab.source).await["status"], "active");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_or_replayed_consent_connects_nothing() {
    let gitlab = GitLab::start().await;
    let (oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    let client = register_application(&gitlab);
    let source = start(&owner, &gitlab, &client).await;
    let callback = format!("{WEB}/v1/integrations/gitlab/callback");

    // The user says no on GitLab's page (RFC 6749, section 4.1.2.1).
    let consent_page = authorize_url(&owner, &source).await;
    let state = consent_page
        .split("state=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let denied = format!(
        "{callback}?error=access_denied&error_description=The+resource+owner+denied+the+request.&state={state}"
    );
    let (status, _, page) = browser_opens(&oore, &denied).await;
    assert_eq!(status, 200);
    assert!(page.contains("GitLab Authorization Failed"), "{page}");
    assert!(
        page.contains("The resource owner denied the request."),
        "{page}"
    );
    assert_eq!(owner.source(&source).await["status"], "inactive");

    // A code that GitLab never gave out.
    let forged = format!("{callback}?code=made-up&state={state}");
    let (_, next, page) = browser_opens(&oore, &forged).await;
    assert_eq!(next, "");
    assert!(page.contains("Authorization failed"), "{page}");
    assert_eq!(owner.source(&source).await["status"], "inactive");

    // A real consent works once: the same address opened again does not.
    let consent_page = authorize_url(&owner, &source).await;
    let back = gitlab.approve(&consent_page, ada).unwrap();
    let (status, _, _) = browser_opens(&oore, &back).await;
    assert!(status.is_redirection());
    assert_eq!(owner.source(&source).await["status"], "active");
    let (_, next, page) = browser_opens(&oore, &back).await;
    assert_eq!(next, "");
    assert!(page.contains("Invalid or expired link"), "{page}");
    // An application GitLab does not know cannot even ask.
    let unknown = OauthClient {
        client_id: "unknown-application".to_string(),
        client_secret: "unknown-secret".to_string(),
    };
    let other = start(&owner, &gitlab, &unknown).await;
    let consent_page = authorize_url(&owner, &other).await;
    assert!(gitlab.approve(&consent_page, ada).is_err());
}

/// "Refresh tokens ... invalidates the existing access_token and
/// refresh_token" (<https://docs.gitlab.com/api/oauth2/#authorization-code-flow>):
/// each renewal must save the new pair.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_token_about_to_expire_is_renewed_with_each_new_refresh_token() {
    let gitlab = GitLab::start().await;
    // Oore renews a token in its last minute. These live half a minute, so
    // every use renews.
    gitlab.set_oauth_token_life(Duration::from_secs(30));
    let (oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    gitlab.project(Namespace::User(ada), "app");
    let client = register_application(&gitlab);
    let source = start(&owner, &gitlab, &client).await;
    consent(&oore, &owner, &gitlab, &source, ada).await;
    let requests = &gitlab.served.shared.requests;
    let renewals = || {
        let asked = requests.matching("POST", "/oauth/token");
        asked
            .into_iter()
            .filter(|asked| asked.body.contains("grant_type=refresh_token"))
            .collect::<Vec<_>>()
    };

    for _ in 0..3 {
        let (status, answer) = owner.sync(&source).await;
        assert_eq!(status, 200, "{answer}");
    }

    let renewed = renewals();
    assert_eq!(renewed.len(), 3, "one renewal for each use");
    assert!(renewed.iter().all(|asked| asked.status == 200));
    let token_of = |asked: &oore_fakes::Asked| {
        let token = asked.body.split("refresh_token=").nth(1).unwrap();
        token.split('&').next().unwrap().to_string()
    };
    assert_ne!(token_of(&renewed[0]), token_of(&renewed[1]));
    assert_ne!(token_of(&renewed[1]), token_of(&renewed[2]));
    assert_eq!(owner.source(&source).await["status"], "active");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewal_whose_answer_is_lost_ends_in_a_request_to_reconnect() {
    let gitlab = GitLab::start().await;
    gitlab.set_oauth_token_life(Duration::from_secs(30));
    let (oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    gitlab.project(Namespace::User(ada), "app");
    let client = register_application(&gitlab);
    let source = start(&owner, &gitlab, &client).await;
    consent(&oore, &owner, &gitlab, &source, ada).await;

    // GitLab renews and replaces the refresh token, and its answer never
    // arrives. That is nobody's refusal yet: Oore says to try again.
    let faults = &gitlab.served.shared.faults;
    faults.plant(Fault::on("POST", "/oauth/token").lose_reply().once());
    let (status, answer) = owner.sync(&source).await;
    assert_eq!(status, 502, "{answer}");
    assert_eq!(answer["code"], "source_api_error");
    assert_eq!(owner.source(&source).await["status"], "active");

    // The refresh token Oore still holds is spent. GitLab refuses it, and
    // only the user can help now.
    let (status, answer) = owner.sync(&source).await;
    assert_eq!(status, 409, "{answer}");
    assert_eq!(answer["code"], "gitlab_reconnect_required");
    let broken = owner.source(&source).await;
    assert_eq!(broken["status"], "error");
    assert_eq!(broken["status_reason"], "refresh_failed");
    let incidents = owner.incidents().await;
    assert_eq!(incidents.len(), 1, "{incidents:?}");
    assert_eq!(incidents[0]["repair_action"], "Reconnect GitLab");

    // Consenting again repairs the source.
    consent(&oore, &owner, &gitlab, &source, ada).await;
    assert_eq!(owner.source(&source).await["status"], "active");
    assert_eq!(owner.incidents().await, Vec::<Value>::new());
    let (status, answer) = owner.sync(&source).await;
    assert_eq!(status, 200, "{answer}");
}

/// Oore renews by its own clock. When GitLab ends an access token sooner,
/// its 401 is checked with `GET /user`
/// (<https://docs.gitlab.com/api/rest/troubleshooting/#status-code-401>) and
/// answered with one renewal, not with a broken source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_token_gitlab_ended_early_is_renewed_once_and_the_source_stays() {
    let (gitlab, _oore, owner, source, _, _, _) = connected().await;
    let requests = &gitlab.served.shared.requests;
    let renewals = || {
        let asked = requests.matching("POST", "/oauth/token");
        let renewals = asked
            .into_iter()
            .filter(|asked| asked.body.contains("grant_type=refresh_token"));
        renewals.map(|asked| asked.status).collect::<Vec<_>>()
    };
    // Three hours pass at GitLab only: its two-hour token is over, and
    // Oore's clock says it is not.
    gitlab
        .served
        .shared
        .clock
        .advance(Duration::from_secs(3 * 3600));

    // The request that meets the 401 fails, and says GitLab's answer.
    let (status, answer) = owner.sync(&source).await;
    assert_eq!(status, 502, "{answer}");
    assert_eq!(renewals(), [200], "one renewal");
    assert_eq!(owner.source(&source).await["status"], "active");
    assert!(owner.incidents().await.is_empty());

    // The next one works with the new token, and renews nothing.
    let (status, answer) = owner.sync(&source).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(renewals(), [200]);
}

/// The user revoked Oore's access on GitLab: the access token and the
/// refresh token are both refused, and the source asks to be reconnected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn access_revoked_on_gitlab_breaks_the_source_after_one_try_to_renew() {
    let (gitlab, _oore, owner, source, _, _, _) = connected().await;
    let requests = &gitlab.served.shared.requests;
    let listing = requests.matching("GET", "/api/v4/projects");
    let authorization = listing[0].authorization.clone().unwrap_or_default();
    gitlab.revoke(authorization.trim_start_matches("Bearer "));

    let (status, answer) = owner.sync(&source).await;

    assert_eq!(status, 502, "{answer}");
    let broken = owner.source(&source).await;
    assert_eq!(broken["status"], "error");
    assert_eq!(broken["status_reason"], "rejected");
    let incidents = owner.incidents().await;
    assert_eq!(incidents.len(), 1, "{incidents:?}");
    assert_eq!(incidents[0]["repair_action"], "Reconnect GitLab");
    let renewals = requests.matching("POST", "/oauth/token");
    let renewals = renewals
        .iter()
        .filter(|asked| asked.body.contains("grant_type=refresh_token"));
    assert_eq!(renewals.count(), 1);
}
