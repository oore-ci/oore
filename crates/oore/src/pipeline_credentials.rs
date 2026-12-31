//! The credentials a `.oore.yaml` file names. `oore pipeline plan` prints
//! them per workflow, and `oore pipeline validate --app` checks them, and
//! every `${{ secrets.NAME }}` reference, against the project's signing
//! library and secrets.
//!
//! The file only names credentials. Which identity a build really signs with
//! can still change in Oore: a pipeline's workflow settings can pick another
//! identity or turn publishing off, and the iOS export method follows the
//! identity's profiles. Offline, the CLI shows what the file names. With
//! `--pipeline`, `validate` applies those settings first, as the daemon does.

use std::collections::BTreeSet;

use oore_contract::{
    BuildPlatform, CredentialPurpose, IosExportMethod, ListCredentialsResponse,
    ListPipelineWorkflowSettingsResponse, ListPipelinesResponse, ListProjectEnvironmentsResponse,
    ListRunnersResponse, ListSecretsResponse, ListSigningIdentitiesResponse,
    PipelineDetailResponse, PipelinePlan, PipelineWorkflowSettings, PlanRequest,
    ProjectStoresResponse, PublishStore, ReleaseStore, RepositoryConfig, SigningIdentity,
    SigningIdentityKind, parse_secret_references,
};

use crate::build_commands::{Api, ApiConnectionArgs};

/// A signing identity a plan names, with the field that names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedIdentity {
    pub platform: &'static str,
    pub name: String,
    pub field: String,
}

/// A secret a plan names outside `${{ secrets.NAME }}` references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedSecret {
    pub name: String,
    pub field: String,
}

/// `workflows.<name>.signing.<platform>` when the workflow names its own
/// identity, else the top-level `signing.<platform>` it inherits.
fn signing_field(config: &RepositoryConfig, workflow: Option<&str>, platform: &str) -> String {
    if let (RepositoryConfig::V2(config), Some(workflow)) = (config, workflow) {
        let own = config
            .workflows
            .get(&workflow.to_string())
            .and_then(|spec| spec.signing.as_ref())
            .is_some_and(|signing| match platform {
                "android" => signing.android.is_some(),
                _ => signing.ios.is_some(),
            });
        if own {
            return format!("workflows.{workflow}.signing.{platform}");
        }
    }
    format!("signing.{platform}")
}

/// The identities a plan signs with, for the platforms it builds.
pub(crate) fn named_identities(
    config: &RepositoryConfig,
    plan: &PipelinePlan,
) -> Vec<NamedIdentity> {
    let mut named = signing_names(config, plan);
    named.retain(|named| match named.platform {
        "android" => plan.platforms.contains(&BuildPlatform::Android),
        _ => plan.platforms.contains(&BuildPlatform::Ios),
    });
    named
}

/// Every identity a plan names. The daemon looks up each of them when it
/// creates a build, also for a platform the workflow does not build.
fn signing_names(config: &RepositoryConfig, plan: &PipelinePlan) -> Vec<NamedIdentity> {
    [
        ("android", &plan.signing.android),
        ("ios", &plan.signing.ios),
    ]
    .into_iter()
    .filter_map(|(platform, name)| {
        let name = name.as_deref()?.trim();
        Some(NamedIdentity {
            platform,
            name: name.to_string(),
            field: signing_field(config, plan.workflow.as_deref(), platform),
        })
    })
    .collect()
}

/// The secrets a plan's store uploads name: Google Play's `service_account`.
pub(crate) fn named_secrets(plan: &PipelinePlan) -> Vec<NamedSecret> {
    plan.publish
        .play
        .as_ref()
        .and_then(|play| {
            let name = play.spec.service_account.as_deref()?.trim();
            Some(NamedSecret {
                name: name.to_string(),
                field: format!("{}.service_account", play.source),
            })
        })
        .into_iter()
        .collect()
}

/// The `${{ secrets.NAME }}` references in a plan's commands and env values,
/// which the runner resolves when the build starts.
pub(crate) fn referenced_secrets(plan: &PipelinePlan) -> Vec<NamedSecret> {
    let commands = plan
        .steps
        .iter()
        .map(|step| (step.source.clone(), step.run.as_str()));
    let env = plan
        .env
        .iter()
        .map(|pair| (format!("env.{}", pair.key), pair.value.as_str()));
    commands
        .chain(env)
        .flat_map(|(field, text)| {
            // Malformed expressions already failed the file's validation.
            parse_secret_references(text)
                .unwrap_or_default()
                .into_iter()
                .map(move |reference| NamedSecret {
                    name: reference.name,
                    field: field.clone(),
                })
        })
        .collect()
}

/// The signing and store credential lines of a version 2 plan.
pub(crate) fn render_credentials(config: &RepositoryConfig, plan: &PipelinePlan) -> String {
    let mut out = String::new();
    let identities = named_identities(config, plan);
    let signed: Vec<(&str, &str, BuildPlatform)> = vec![
        ("android", "Android", BuildPlatform::Android),
        ("ios", "iOS", BuildPlatform::Ios),
    ]
    .into_iter()
    .filter(|(_, _, platform)| plan.platforms.contains(platform))
    .collect();
    if !signed.is_empty() {
        out.push_str("  signing:\n");
        for (key, label, _) in &signed {
            match identities.iter().find(|identity| identity.platform == *key) {
                Some(identity) => out.push_str(&format!(
                    "    {key}: identity {} ({})\n",
                    identity.name, identity.field
                )),
                None => out.push_str(&format!(
                    "    {key}: the pipeline's {label} signing settings\n"
                )),
            }
        }
    }
    if plan.platforms.contains(&BuildPlatform::Ios) {
        let identity = identities
            .iter()
            .find(|identity| identity.platform == "ios")
            .map(|identity| format!("identity {}", identity.name));
        let line = if plan.publish.needs_app_store_export() {
            format!(
                "App Store, because the workflow uploads to App Store Connect; {} must hold App Store profiles",
                identity.as_deref().unwrap_or("the pipeline's iOS signing")
            )
        } else {
            match identity {
                Some(identity) => {
                    format!("follows the profiles of {identity}: App Store or ad hoc")
                }
                None => "follows the pipeline's iOS signing settings".to_string(),
            }
        };
        out.push_str(&format!("  ios export: {line}\n"));
    }
    let mut stores = Vec::new();
    if let Some(play) = &plan.publish.play {
        stores.push(match named_secrets(plan).first() {
            Some(secret) => format!(
                "google play: service account secret {} ({})",
                secret.name, secret.field
            ),
            None => format!(
                "google play: the service account of the app's Google Play connection ({} sets no service_account)",
                play.source
            ),
        });
    }
    if plan.publish.needs_app_store_export() {
        stores.push(
            "app store connect: the API key of the app's App Store Connect connection".to_string(),
        );
    }
    for environment in &plan.publish.environments {
        stores.push(format!(
            "{} environment: {} ({}), with its store, track and rollout policy",
            oore_contract::pipeline_config::platform_key(&environment.spec.platform),
            environment.spec.environment,
            environment.source
        ));
    }
    if !stores.is_empty() {
        out.push_str("  store credentials:\n");
        for line in stores {
            out.push_str(&format!("    {line}\n"));
        }
    }
    out
}

/// What a project holds, as the session can see it.
#[derive(Debug, Default)]
pub(crate) struct ProjectCredentials {
    pub identities: Vec<SigningIdentity>,
    /// Project secrets, plus the pipeline's when one was named, plus the
    /// instance's when the session may list them.
    pub secrets: BTreeSet<String>,
    pub pipeline_listed: bool,
    /// The workflow the named pipeline picks. `None` when it runs them all.
    pub pipeline_workflow: Option<String>,
    /// What the named pipeline puts in place of the file, per workflow.
    pub workflow_settings: Vec<PipelineWorkflowSettings>,
    pub instance_listed: bool,
    /// The app's environments by key and store, when the session may list
    /// them.
    pub environments: Option<Vec<(String, ReleaseStore)>>,
    /// Stores the app's uploads have no account for.
    pub store_gaps: Vec<StoreGap>,
    /// The named pipeline keeps a Google Play account whose key is gone.
    pub own_play_key_missing: bool,
    /// The platforms the named pipeline builds unless told otherwise.
    pub pipeline_platforms: Vec<BuildPlatform>,
    /// Workflows whose uploads some pipeline turns off, with that pipeline.
    /// Only when no pipeline was named to check for.
    pub uploads_off: Vec<(String, String)>,
    /// A Mac runner is connected. Without one, a build of both platforms
    /// makes the Android app alone.
    pub mac_connected: bool,
    /// What could not be checked.
    pub notes: Vec<String>,
}

/// A store that an upload without an account of its own cannot reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreGap {
    pub store: PublishStore,
    pub reason: String,
    /// Pipelines that keep an account of their own, when none was named to
    /// check for. Their uploads still work.
    pub spared: Vec<String>,
}

fn store_name(store: PublishStore) -> &'static str {
    match store {
        PublishStore::AppStore => "App Store Connect",
        PublishStore::GooglePlay => "Google Play",
    }
}

/// Uploads take the pipeline's saved account, else the one the app is
/// connected with.
fn store_gaps(
    stores: &ProjectStoresResponse,
    pipeline_id: Option<&str>,
    secrets: &BTreeSet<String>,
    own_play_key_missing: bool,
) -> Vec<StoreGap> {
    let not_connected = |store| {
        Some(format!(
            "the app has no {} account connected",
            store_name(store)
        ))
    };
    let play = match &stores.google_play {
        None => not_connected(PublishStore::GooglePlay),
        Some(play)
            if play.service_account_secret_present
                || secrets.contains(&play.service_account_secret) =>
        {
            None
        }
        Some(play) => Some(format!(
            "the key '{}' of the app's Google Play connection is not stored",
            play.service_account_secret
        )),
    };
    let app_store = match &stores.app_store {
        None => not_connected(PublishStore::AppStore),
        Some(_) => None,
    };
    [
        (PublishStore::GooglePlay, play),
        (PublishStore::AppStore, app_store),
    ]
    .into_iter()
    .filter_map(|(store, reason)| {
        let reason = reason?;
        let mut own = stores.overrides.iter().filter(|own| own.store == store);
        let spared = match pipeline_id {
            Some(id) => {
                let keeps_own = own.any(|own| own.pipeline_id == id);
                if keeps_own && !(store == PublishStore::GooglePlay && own_play_key_missing) {
                    return None;
                }
                Vec::new()
            }
            None => own.map(|own| own.pipeline_name.clone()).collect(),
        };
        Some(StoreGap {
            store,
            reason,
            spared,
        })
    })
    .collect()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CheckOutcome {
    pub errors: Vec<String>,
    pub notes: Vec<String>,
    pub identities_checked: usize,
    pub secrets_checked: usize,
    pub environments_checked: usize,
}

fn kind_label(kind: SigningIdentityKind) -> &'static str {
    match kind {
        SigningIdentityKind::AndroidKeystore => "Android keystore",
        SigningIdentityKind::IosDistribution => "iOS distribution",
    }
}

/// `a`, `a or b`, `a, b or c`.
fn or_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [only] => (*only).to_string(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

/// Where the file names an App Store Connect upload that can run.
fn app_store_source(plan: &PipelinePlan) -> Option<&str> {
    let publish = &plan.publish;
    let app_store = publish.app_store.as_ref().filter(|p| p.error.is_none());
    let testflight = publish.testflight.as_ref().filter(|p| p.error.is_none());
    app_store
        .map(|p| p.source.as_str())
        .or(testflight.map(|p| p.source.as_str()))
}

/// Says when the upload at `source` has no account to go through.
fn check_store_account(
    outcome: &mut CheckOutcome,
    project: &ProjectCredentials,
    plan: &PipelinePlan,
    store: PublishStore,
    source: &str,
) {
    let Some(gap) = project.store_gaps.iter().find(|gap| gap.store == store) else {
        return;
    };
    let problem = format!("{source} has no account to upload with: {}", gap.reason);
    let off: Vec<&str> = project
        .uploads_off
        .iter()
        .filter(|(workflow, _)| Some(workflow.as_str()) == plan.workflow.as_deref())
        .map(|(_, pipeline)| pipeline.as_str())
        .collect();
    if !off.is_empty() {
        push_once(
            &mut outcome.notes,
            format!(
                "{problem}; these pipelines turn the workflow's uploads off: {}. Name one with `--pipeline` to check it",
                off.join(", ")
            ),
        );
    } else if store == PublishStore::AppStore
        && plan.platforms.contains(&BuildPlatform::Android)
        && !project.mac_connected
    {
        push_once(
            &mut outcome.notes,
            format!("{problem}; the upload fails when a Mac runner builds the iOS app"),
        );
    } else if gap.spared.is_empty() {
        push_once(
            &mut outcome.errors,
            format!(
                "{problem}; connect {} on the app's Releases tab",
                store_name(store)
            ),
        );
    } else {
        push_once(
            &mut outcome.notes,
            format!(
                "{problem}; only these pipelines keep an account of their own: {}. Name one with `--pipeline` to check it",
                gap.spared.join(", ")
            ),
        );
    }
}

fn push_once(list: &mut Vec<String>, line: String) {
    if !list.contains(&line) {
        list.push(line);
    }
}

/// Check every name the plans give against what the project holds. A name
/// the project does not have is an error, as it would refuse the build or
/// fail its signing or publish step.
pub(crate) fn check_credentials(
    config: &RepositoryConfig,
    plans: &[PipelinePlan],
    project: &ProjectCredentials,
    project_id: &str,
) -> CheckOutcome {
    let mut outcome = CheckOutcome::default();
    let mut identities = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    let mut environments = BTreeSet::new();
    for plan in plans {
        let settings = project
            .workflow_settings
            .iter()
            .find(|settings| Some(settings.workflow.as_str()) == plan.workflow.as_deref());
        let publishes = settings.is_none_or(|settings| settings.publish_enabled != Some(false));
        let scope = plan
            .workflow
            .as_deref()
            .map(|workflow| format!("workflow {workflow}"))
            .unwrap_or_else(|| "the file".to_string());
        // A key that fails the file's own checks is already reported.
        for planned in plan
            .publish
            .environments
            .iter()
            .filter(|p| p.error.is_none())
        {
            let key = &planned.spec.environment;
            environments.insert(key.clone());
            let Some(listed) = &project.environments else {
                push_once(
                    &mut outcome.notes,
                    format!(
                        "{} names environment '{key}'; this session cannot list the project's environments, so it was not checked",
                        planned.source
                    ),
                );
                continue;
            };
            let expected = match planned.spec.platform {
                BuildPlatform::Ios => ReleaseStore::AppStore,
                _ => ReleaseStore::GooglePlay,
            };
            match listed.iter().find(|(listed_key, _)| listed_key == key) {
                None => push_once(
                    &mut outcome.errors,
                    format!(
                        "{} names environment '{key}', which project {project_id} does not have; add it as a track with `oore api create_project_environment`",
                        planned.source
                    ),
                ),
                Some((_, store)) if *store != expected => push_once(
                    &mut outcome.errors,
                    format!(
                        "{} names environment '{key}', which releases to {}; {} uploads need an environment on {}",
                        planned.source,
                        store_label(*store),
                        oore_contract::pipeline_config::platform_key(&planned.spec.platform),
                        store_label(expected)
                    ),
                ),
                Some(_) if publishes => {
                    let store = match planned.spec.platform {
                        BuildPlatform::Ios => PublishStore::AppStore,
                        _ => PublishStore::GooglePlay,
                    };
                    check_store_account(&mut outcome, project, plan, store, &planned.source);
                }
                Some(_) => {}
            }
        }
        if publishes
            && let Some(play) = &plan.publish.play
            && play.error.is_none()
            && play.spec.service_account.is_none()
        {
            let store = PublishStore::GooglePlay;
            check_store_account(&mut outcome, project, plan, store, &play.source);
        }
        if publishes && let Some(source) = app_store_source(plan) {
            let store = PublishStore::AppStore;
            check_store_account(&mut outcome, project, plan, store, source);
        }
        // As the daemon does when it creates the build: an identity the
        // pipeline picks replaces the one the file names.
        let mut named = signing_names(config, plan);
        let picks = settings.map(|settings| {
            [
                ("android", &settings.android_identity_id),
                ("ios", &settings.ios_identity_id),
            ]
        });
        for (platform, picked) in picks.into_iter().flatten() {
            let Some(picked) = picked else { continue };
            named.retain(|named| named.platform != platform);
            match project.identities.iter().find(|i| i.id == *picked) {
                Some(identity) => named.push(NamedIdentity {
                    platform,
                    name: identity.name.clone(),
                    field: format!("the pipeline's {platform} setting for {scope}"),
                }),
                None => push_once(
                    &mut outcome.errors,
                    format!(
                        "the pipeline's {platform} setting for {scope} picks a signing identity that app {project_id} no longer has"
                    ),
                ),
            }
        }
        for named in named {
            identities.insert(named.name.clone());
            let expected = match named.platform {
                "android" => SigningIdentityKind::AndroidKeystore,
                _ => SigningIdentityKind::IosDistribution,
            };
            let Some(identity) = project
                .identities
                .iter()
                .find(|identity| identity.name == named.name)
            else {
                push_once(
                    &mut outcome.errors,
                    format!(
                        "{} names signing identity '{}', which project {project_id} does not have; add it under Signing files on the app's Settings tab",
                        named.field, named.name
                    ),
                );
                continue;
            };
            if identity.kind != expected {
                push_once(
                    &mut outcome.errors,
                    format!(
                        "{} names '{}', which is an {} identity; {} signing needs an {} identity",
                        named.field,
                        named.name,
                        kind_label(identity.kind),
                        named.platform,
                        kind_label(expected)
                    ),
                );
                continue;
            }
            if expected == SigningIdentityKind::IosDistribution
                && publishes
                && plan.publish.needs_app_store_export()
                && identity.export_method == Some(IosExportMethod::AdHoc)
            {
                push_once(
                    &mut outcome.errors,
                    format!(
                        "{scope} uploads to App Store Connect, but {} names '{}', which holds ad hoc profiles; use an identity with App Store profiles",
                        named.field, named.name
                    ),
                );
            }
        }
        // Nothing is uploaded when the pipeline turns publishing off.
        let store_secrets = if publishes {
            named_secrets(plan)
        } else {
            Vec::new()
        };
        for named in store_secrets.into_iter().chain(referenced_secrets(plan)) {
            secrets.insert(named.name.clone());
            if project.secrets.contains(&named.name) {
                continue;
            }
            let mut scopes = vec!["project"];
            if project.pipeline_listed {
                scopes.push("pipeline");
            }
            if project.instance_listed {
                scopes.push("instance");
                push_once(
                    &mut outcome.errors,
                    format!(
                        "{} names secret '{}', which is not a {} secret",
                        named.field,
                        named.name,
                        or_list(&scopes)
                    ),
                );
            } else {
                push_once(
                    &mut outcome.notes,
                    format!(
                        "{} names secret '{}', which is not a {} secret; this session cannot list instance secrets, so it was not checked there",
                        named.field,
                        named.name,
                        or_list(&scopes)
                    ),
                );
            }
        }
    }
    outcome.identities_checked = identities.len();
    outcome.secrets_checked = secrets.len();
    outcome.environments_checked = environments.len();
    outcome
}

fn store_label(store: ReleaseStore) -> &'static str {
    match store {
        ReleaseStore::AppStore => "the App Store",
        _ => "Google Play",
    }
}

/// Every workflow's plan, for every platform it builds.
pub(crate) fn plan_every_workflow(config: &RepositoryConfig) -> anyhow::Result<Vec<PipelinePlan>> {
    let names = config.workflow_names();
    let workflows: Vec<Option<&str>> = if names.is_empty() {
        vec![None]
    } else {
        names.into_iter().map(Some).collect()
    };
    workflows
        .into_iter()
        .map(|workflow| plan_workflow(config, workflow))
        .collect()
}

fn plan_workflow(
    config: &RepositoryConfig,
    workflow: Option<&str>,
) -> anyhow::Result<PipelinePlan> {
    config
        .plan(PlanRequest {
            workflow,
            selected_platforms: None,
            build_play_bundle: false,
        })
        .map_err(anyhow::Error::msg)
}

async fn load_project_credentials(
    api: &Api,
    project_id: &str,
    pipeline_id: Option<&str>,
) -> anyhow::Result<ProjectCredentials> {
    let base = &api.daemon_url;
    let identities: ListSigningIdentitiesResponse = api
        .send(
            api.client.get(format!(
                "{base}/v1/projects/{project_id}/signing-identities"
            )),
            "signing identity listing",
        )
        .await?;
    let project_secrets: ListSecretsResponse = api
        .send(
            api.client
                .get(format!("{base}/v1/projects/{project_id}/secrets")),
            "project secret listing",
        )
        .await?;
    let mut credentials = ProjectCredentials {
        identities: identities.identities,
        secrets: project_secrets
            .secrets
            .into_iter()
            .map(|secret| secret.name)
            .collect(),
        ..ProjectCredentials::default()
    };
    if let Some(pipeline_id) = pipeline_id {
        let detail: PipelineDetailResponse = api
            .send(
                api.client.get(format!("{base}/v1/pipelines/{pipeline_id}")),
                "pipeline lookup",
            )
            .await?;
        if detail.pipeline.project_id != project_id {
            anyhow::bail!(
                "pipeline {pipeline_id} belongs to project {}, not {project_id}",
                detail.pipeline.project_id
            );
        }
        let pipeline_secrets: ListSecretsResponse = api
            .send(
                api.client
                    .get(format!("{base}/v1/pipelines/{pipeline_id}/secrets")),
                "pipeline secret listing",
            )
            .await?;
        credentials.secrets.extend(
            pipeline_secrets
                .secrets
                .into_iter()
                .map(|secret| secret.name),
        );
        credentials.pipeline_listed = true;
        credentials.pipeline_workflow = detail.pipeline.workflow;
        credentials.pipeline_platforms = detail.pipeline.execution_config.platforms;
        let settings: ListPipelineWorkflowSettingsResponse = api
            .send(
                api.client.get(format!(
                    "{base}/v1/pipelines/{pipeline_id}/workflow-settings"
                )),
                "workflow settings listing",
            )
            .await?;
        credentials.workflow_settings = settings.settings;
    }
    let instance: Option<ListSecretsResponse> = api
        .send_unless_forbidden(
            api.client.get(format!("{base}/v1/secrets")),
            "instance secret listing",
        )
        .await?;
    if let Some(instance) = instance {
        credentials
            .secrets
            .extend(instance.secrets.into_iter().map(|secret| secret.name));
        credentials.instance_listed = true;
    }
    let environments: Option<ListProjectEnvironmentsResponse> = api
        .send_unless_forbidden(
            api.client
                .get(format!("{base}/v1/projects/{project_id}/environments")),
            "environment listing",
        )
        .await?;
    credentials.environments = environments.map(|listed| {
        listed
            .environments
            .into_iter()
            .map(|environment| (environment.key, environment.store))
            .collect()
    });
    let stores: ProjectStoresResponse = api
        .send(
            api.client
                .get(format!("{base}/v1/projects/{project_id}/stores")),
            "store connection lookup",
        )
        .await?;
    credentials.own_play_key_missing = match pipeline_id {
        Some(id) if keeps_own_play_account(&stores, id) => {
            let stored: Option<ListCredentialsResponse> = api
                .send_unless_forbidden(
                    api.client
                        .get(format!("{base}/v1/projects/{project_id}/credentials")),
                    "credential listing",
                )
                .await?;
            if stored.is_none() {
                credentials.notes.push(
                    "this session cannot list stored credentials, so the key of the pipeline's own Google Play account was not checked"
                        .to_string(),
                );
            }
            stored.is_some_and(|stored| !play_key_stored_for(&stored, id))
        }
        _ => false,
    };
    credentials.store_gaps = store_gaps(
        &stores,
        pipeline_id,
        &credentials.secrets,
        credentials.own_play_key_missing,
    );
    if credentials.store_gaps.is_empty() {
        return Ok(credentials);
    }
    // What can make an upload without an account harmless.
    if pipeline_id.is_none() {
        credentials.uploads_off = uploads_off(api, project_id).await?;
    }
    let runners: Option<ListRunnersResponse> = api
        .send_unless_forbidden(
            api.client.get(format!("{base}/v1/runners?limit=100")),
            "runner listing",
        )
        .await?;
    credentials.mac_connected = runners.is_some_and(|listed| {
        listed
            .runners
            .iter()
            .any(|runner| runner.labels.iter().any(|label| label == "macos"))
    });
    Ok(credentials)
}

/// The workflows whose uploads the app's pipelines turn off, each with the
/// pipeline's name.
async fn uploads_off(api: &Api, project_id: &str) -> anyhow::Result<Vec<(String, String)>> {
    let base = &api.daemon_url;
    let listed: ListPipelinesResponse = api
        .send(
            api.client.get(format!(
                "{base}/v1/projects/{project_id}/pipelines?limit=100"
            )),
            "pipeline listing",
        )
        .await?;
    let mut off = Vec::new();
    for pipeline in listed.pipelines {
        let settings: ListPipelineWorkflowSettingsResponse = api
            .send(
                api.client.get(format!(
                    "{base}/v1/pipelines/{}/workflow-settings",
                    pipeline.id
                )),
                "workflow settings listing",
            )
            .await?;
        off.extend(
            settings
                .settings
                .into_iter()
                .filter(|settings| settings.publish_enabled == Some(false))
                .map(|settings| (settings.workflow, pipeline.name.clone())),
        );
    }
    Ok(off)
}

fn keeps_own_play_account(stores: &ProjectStoresResponse, pipeline_id: &str) -> bool {
    stores
        .overrides
        .iter()
        .any(|own| own.store == PublishStore::GooglePlay && own.pipeline_id == pipeline_id)
}

/// Whether one of the stored credentials is the pipeline's own Google Play
/// account.
fn play_key_stored_for(stored: &ListCredentialsResponse, pipeline_id: &str) -> bool {
    stored.credentials.iter().any(|credential| {
        credential.used_by.iter().any(|using| {
            using.purpose == CredentialPurpose::GooglePlay
                && using.pipeline_id.as_deref() == Some(pipeline_id)
        })
    })
}

/// What a file that passed [`validate_against_project`] was checked for.
pub(crate) struct ProjectCheck {
    pub(crate) summary: String,
    pub(crate) notes: Vec<String>,
}

/// `oore pipeline validate --app`: check the file's names through the API.
pub(crate) async fn validate_against_project(
    path: &str,
    config: &RepositoryConfig,
    app: &str,
    pipeline: Option<&str>,
    connection: &ApiConnectionArgs,
) -> anyhow::Result<ProjectCheck> {
    let mut plans = plan_every_workflow(config)?;
    let api = Api::connect(connection)?;
    let project_id = &crate::ops::app_id(&api, app).await?;
    let pipeline_id = match pipeline {
        Some(pipeline) => Some(crate::ops::pipeline_id(&api, pipeline, Some(project_id)).await?),
        None => None,
    };
    let project = load_project_credentials(&api, project_id, pipeline_id.as_deref()).await?;
    // The file's other workflows may name secrets of the pipelines that run
    // them, which this one neither has nor needs.
    if let Some(workflow) = project.pipeline_workflow.as_deref() {
        plans = vec![plan_workflow(config, Some(workflow))?];
    }
    let mut outcome = check_credentials(config, &plans, &project, project_id);
    outcome.notes.extend(project.notes);
    if project.own_play_key_missing && project.pipeline_platforms.contains(&BuildPlatform::Android)
    {
        outcome.notes.push(
            "the key of the pipeline's own Google Play account is not stored; unless that upload is turned off, Oore refuses to start its builds by hand"
                .to_string(),
        );
    }
    if pipeline_id.is_some() && plans.len() > 1 {
        outcome.notes.push(
            "the pipeline picks no default workflow, so a build started by hand must name one"
                .to_string(),
        );
    }
    for note in &outcome.notes {
        eprintln!("note: {note}");
    }
    for error in &outcome.errors {
        eprintln!("error: {error}");
    }
    if !outcome.errors.is_empty() {
        anyhow::bail!(
            "{path} has {} against app {app}",
            match outcome.errors.len() {
                1 => "1 credential error".to_string(),
                count => format!("{count} credential errors"),
            }
        );
    }
    Ok(ProjectCheck {
        summary: format!(
            "{path} is valid; checked {} against app {app}",
            checked_summary(&outcome)
        ),
        notes: outcome.notes,
    })
}

fn checked_summary(outcome: &CheckOutcome) -> String {
    let plural = |count: usize, one: &str, many: &str| match count {
        1 => format!("1 {one}"),
        _ => format!("{count} {many}"),
    };
    let mut parts = vec![
        plural(
            outcome.identities_checked,
            "signing identity",
            "signing identities",
        ),
        plural(outcome.secrets_checked, "secret", "secrets"),
    ];
    if outcome.environments_checked > 0 {
        parts.push(plural(
            outcome.environments_checked,
            "environment",
            "environments",
        ));
    }
    match parts.as_slice() {
        [first, second] => format!("{first} and {second}"),
        _ => {
            let last = parts.pop().unwrap_or_default();
            format!("{}, and {last}", parts.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oore_contract::parse_repository_config;

    const FILE: &str = "version: 2
signing:
  android: upload-key
targets:
  android:
    build: flutter build apk --release
  ios:
    build: flutter build ipa --release
workflows:
  adhoc:
    signing: { ios: coin-adhoc }
  release:
    signing: { ios: coin-store }
    targets:
      android:
        build: flutter build appbundle --release
        publish:
          play: { track: internal, service_account: PLAY_RELEASE }
      ios:
        build: flutter build ipa --release
        publish:
          app_store: { destination: testflight, groups: [QA] }
";

    fn config() -> RepositoryConfig {
        parse_repository_config(FILE).unwrap()
    }

    fn plan(config: &RepositoryConfig, workflow: &str) -> PipelinePlan {
        config
            .plan(PlanRequest {
                workflow: Some(workflow),
                selected_platforms: None,
                build_play_bundle: false,
            })
            .unwrap()
    }

    fn identity(
        name: &str,
        kind: SigningIdentityKind,
        export_method: Option<IosExportMethod>,
    ) -> SigningIdentity {
        SigningIdentity {
            id: format!("id-{name}"),
            project_id: "proj-1".to_string(),
            name: name.to_string(),
            kind,
            filename: None,
            key_alias: None,
            team_id: None,
            export_method,
            expires_at: None,
            profiles: Vec::new(),
            used_by: Vec::new(),
            used_by_pipelines: Vec::new(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn plan_prints_the_identities_store_credentials_and_export_per_workflow() {
        let config = config();
        assert_eq!(
            render_credentials(&config, &plan(&config, "release")),
            "  signing:\n\
             \x20   android: identity upload-key (signing.android)\n\
             \x20   ios: identity coin-store (workflows.release.signing.ios)\n\
             \x20 ios export: App Store, because the workflow uploads to App Store Connect; identity coin-store must hold App Store profiles\n\
             \x20 store credentials:\n\
             \x20   google play: service account secret PLAY_RELEASE (workflows.release.targets.android.publish.play.service_account)\n\
             \x20   app store connect: the API key of the app's App Store Connect connection\n"
        );
        assert_eq!(
            render_credentials(&config, &plan(&config, "adhoc")),
            "  signing:\n\
             \x20   android: identity upload-key (signing.android)\n\
             \x20   ios: identity coin-adhoc (workflows.adhoc.signing.ios)\n\
             \x20 ios export: follows the profiles of identity coin-adhoc: App Store or ad hoc\n"
        );

        // Nothing named: the pipeline's settings sign, and only built
        // platforms are listed.
        let bare = parse_repository_config(
            "version: 2\ntargets:\n  android:\n    build: flutter build appbundle\n    publish:\n      play: { track: internal }\n",
        )
        .unwrap();
        let bare_plan = bare
            .plan(PlanRequest {
                workflow: None,
                selected_platforms: None,
                build_play_bundle: false,
            })
            .unwrap();
        assert_eq!(
            render_credentials(&bare, &bare_plan),
            "  signing:\n\
             \x20   android: the pipeline's Android signing settings\n\
             \x20 store credentials:\n\
             \x20   google play: the service account of the app's Google Play connection (targets.android.publish.play sets no service_account)\n"
        );
    }

    #[test]
    fn validate_accepts_names_the_project_holds() {
        let config = config();
        let plans = plan_every_workflow(&config).unwrap();
        let project = ProjectCredentials {
            identities: vec![
                identity("upload-key", SigningIdentityKind::AndroidKeystore, None),
                identity(
                    "coin-adhoc",
                    SigningIdentityKind::IosDistribution,
                    Some(IosExportMethod::AdHoc),
                ),
                identity(
                    "coin-store",
                    SigningIdentityKind::IosDistribution,
                    Some(IosExportMethod::AppStore),
                ),
            ],
            secrets: BTreeSet::from(["PLAY_RELEASE".to_string()]),
            pipeline_listed: false,
            pipeline_workflow: None,
            workflow_settings: Vec::new(),
            instance_listed: true,
            environments: None,
            store_gaps: Vec::new(),
            own_play_key_missing: false,
            pipeline_platforms: Vec::new(),
            uploads_off: Vec::new(),
            mac_connected: false,
            notes: Vec::new(),
        };
        let outcome = check_credentials(&config, &plans, &project, "proj-1");
        assert_eq!(outcome.errors, Vec::<String>::new());
        assert_eq!(outcome.notes, Vec::<String>::new());
        assert_eq!(outcome.identities_checked, 3);
        assert_eq!(outcome.secrets_checked, 1);
        assert_eq!(
            checked_summary(&outcome),
            "3 signing identities and 1 secret"
        );
    }

    #[test]
    fn an_identity_the_pipeline_picks_is_checked_in_place_of_the_files() {
        let config = config();
        let plans = vec![plan(&config, "release")];
        let ios = |name, method| identity(name, SigningIdentityKind::IosDistribution, Some(method));
        let mut project = ProjectCredentials {
            identities: vec![
                identity("upload-key", SigningIdentityKind::AndroidKeystore, None),
                ios("coin-store", IosExportMethod::AppStore),
                ios("coin-adhoc", IosExportMethod::AdHoc),
            ],
            secrets: BTreeSet::from(["PLAY_RELEASE".to_string()]),
            pipeline_listed: true,
            pipeline_workflow: Some("release".to_string()),
            workflow_settings: Vec::new(),
            instance_listed: true,
            environments: None,
            store_gaps: Vec::new(),
            own_play_key_missing: false,
            pipeline_platforms: Vec::new(),
            uploads_off: Vec::new(),
            mac_connected: false,
            notes: Vec::new(),
        };
        let mut errors = |workflow: &str, picked: &str, publish_enabled| {
            project.workflow_settings = vec![PipelineWorkflowSettings {
                workflow: workflow.to_string(),
                ios_identity_id: Some(picked.to_string()),
                publish_enabled,
                ..PipelineWorkflowSettings::default()
            }];
            check_credentials(&config, &plans, &project, "proj-1").errors
        };
        assert_eq!(
            errors("release", "id-coin-adhoc", None),
            [
                "workflow release uploads to App Store Connect, but the pipeline's ios setting for workflow release names 'coin-adhoc', which holds ad hoc profiles; use an identity with App Store profiles"
            ]
        );
        assert_eq!(
            errors("release", "id-deleted", None),
            [
                "the pipeline's ios setting for workflow release picks a signing identity that app proj-1 no longer has"
            ]
        );
        // No upload, so ad hoc profiles are fine; and another workflow's
        // settings do not count.
        assert!(errors("release", "id-coin-adhoc", Some(false)).is_empty());
        assert!(errors("adhoc", "id-deleted", None).is_empty());
    }

    #[test]
    fn validate_turns_missing_and_mismatched_names_into_errors() {
        let config = config();
        let plans = plan_every_workflow(&config).unwrap();
        let project = ProjectCredentials {
            identities: vec![
                // An iOS identity where Android needs a keystore.
                identity(
                    "upload-key",
                    SigningIdentityKind::IosDistribution,
                    Some(IosExportMethod::AppStore),
                ),
                // Ad hoc profiles for a workflow that uploads to TestFlight.
                identity(
                    "coin-store",
                    SigningIdentityKind::IosDistribution,
                    Some(IosExportMethod::AdHoc),
                ),
            ],
            secrets: BTreeSet::new(),
            pipeline_listed: true,
            pipeline_workflow: None,
            workflow_settings: Vec::new(),
            instance_listed: true,
            environments: None,
            store_gaps: Vec::new(),
            own_play_key_missing: false,
            pipeline_platforms: Vec::new(),
            uploads_off: Vec::new(),
            mac_connected: false,
            notes: Vec::new(),
        };
        let outcome = check_credentials(&config, &plans, &project, "proj-1");
        assert_eq!(
            outcome.errors,
            vec![
                // Inherited by both workflows, reported once.
                "signing.android names 'upload-key', which is an iOS distribution identity; android signing needs an Android keystore identity".to_string(),
                "workflows.adhoc.signing.ios names signing identity 'coin-adhoc', which project proj-1 does not have; add it under Signing files on the app's Settings tab".to_string(),
                "workflow release uploads to App Store Connect, but workflows.release.signing.ios names 'coin-store', which holds ad hoc profiles; use an identity with App Store profiles".to_string(),
                "workflows.release.targets.android.publish.play.service_account names secret 'PLAY_RELEASE', which is not a project, pipeline or instance secret".to_string(),
            ]
        );
    }

    #[test]
    fn validate_notes_secrets_it_cannot_check_in_the_instance_scope() {
        let config = config();
        let plans = plan_every_workflow(&config).unwrap();
        let project = ProjectCredentials {
            identities: vec![
                identity("upload-key", SigningIdentityKind::AndroidKeystore, None),
                identity("coin-adhoc", SigningIdentityKind::IosDistribution, None),
                identity("coin-store", SigningIdentityKind::IosDistribution, None),
            ],
            ..ProjectCredentials::default()
        };
        let outcome = check_credentials(&config, &plans, &project, "proj-1");
        assert!(outcome.errors.is_empty());
        assert_eq!(
            outcome.notes,
            vec!["workflows.release.targets.android.publish.play.service_account names secret 'PLAY_RELEASE', which is not a project secret; this session cannot list instance secrets, so it was not checked there".to_string()]
        );
    }

    #[test]
    fn validate_checks_secret_references_in_commands_and_env() {
        let config = parse_repository_config(
            "version: 2
targets:
  android:
    build: flutter build apk --dart-define=DSN=${{ secrets.SENTRY_DSN }}
steps:
  - name: Get packages
    run: flutter pub get
  - name: Codegen
    run: echo ${{ secrets.PUB_TOKEN }} && echo ${{secrets.SENTRY_DSN}}
  - build
env:
  TOKEN: ${{ secrets.API_TOKEN }}
workflows:
  adhoc: {}
  release:
    env:
      TOKEN: ${{ secrets.RELEASE_TOKEN }}
",
        )
        .unwrap();
        let plans = plan_every_workflow(&config).unwrap();
        let project = ProjectCredentials {
            secrets: BTreeSet::from(["SENTRY_DSN".to_string(), "API_TOKEN".to_string()]),
            pipeline_listed: true,
            pipeline_workflow: None,
            workflow_settings: Vec::new(),
            instance_listed: true,
            ..ProjectCredentials::default()
        };
        let outcome = check_credentials(&config, &plans, &project, "proj-1");
        assert_eq!(
            outcome.errors,
            vec![
                // Named by both workflows, reported once.
                "steps[1].run names secret 'PUB_TOKEN', which is not a project, pipeline or instance secret".to_string(),
                "env.TOKEN names secret 'RELEASE_TOKEN', which is not a project, pipeline or instance secret".to_string(),
            ]
        );
        assert_eq!(outcome.secrets_checked, 4);

        let held = ProjectCredentials {
            secrets: ["SENTRY_DSN", "API_TOKEN", "PUB_TOKEN", "RELEASE_TOKEN"]
                .map(String::from)
                .into(),
            instance_listed: true,
            ..ProjectCredentials::default()
        };
        let outcome = check_credentials(&config, &plans, &held, "proj-1");
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(
            checked_summary(&outcome),
            "0 signing identities and 4 secrets"
        );
    }

    #[test]
    fn version_1_files_have_their_secret_references_checked() {
        let config = parse_repository_config(
            "version: 1\nplatforms: [android]\ncommands:\n  build: ['flutter build apk --dart-define=DSN=${{ secrets.SENTRY_DSN }}']\n",
        )
        .unwrap();
        let plans = plan_every_workflow(&config).unwrap();
        let outcome = check_credentials(&config, &plans, &ProjectCredentials::default(), "p");
        assert_eq!(outcome.secrets_checked, 1);
        assert_eq!(outcome.notes.len(), 1, "{:?}", outcome.notes);
        assert!(
            outcome.notes[0].contains("'SENTRY_DSN'"),
            "{:?}",
            outcome.notes
        );
    }

    #[test]
    fn version_1_files_name_no_credentials() {
        let config = parse_repository_config(
            "version: 1\nplatforms: [android]\ncommands:\n  build: ['flutter build apk']\n",
        )
        .unwrap();
        let plans = plan_every_workflow(&config).unwrap();
        let outcome = check_credentials(&config, &plans, &ProjectCredentials::default(), "p");
        assert_eq!(outcome, CheckOutcome::default());
    }

    #[test]
    fn environment_keys_are_checked_against_the_project() {
        let config = parse_repository_config(
            "version: 2\ntargets:\n  android:\n    build: flutter build appbundle\n    publish: { environment: beta }\n  ios:\n    build: flutter build ipa\n    publish: { environment: beta }\n",
        )
        .unwrap();
        let plans = plan_every_workflow(&config).unwrap();
        let rendered = render_credentials(&config, &plans[0]);
        assert!(
            rendered.contains("android environment: beta (targets.android.publish.environment)"),
            "{rendered}"
        );

        let project = ProjectCredentials {
            environments: Some(vec![("beta".into(), ReleaseStore::GooglePlay)]),
            ..ProjectCredentials::default()
        };
        let outcome = check_credentials(&config, &plans, &project, "proj-1");
        assert_eq!(
            outcome.errors,
            vec![
                "targets.ios.publish.environment names environment 'beta', which releases to Google Play; ios uploads need an environment on the App Store"
                    .to_string()
            ]
        );
        assert_eq!(
            checked_summary(&outcome),
            "0 signing identities, 0 secrets, and 1 environment"
        );

        let missing = check_credentials(
            &config,
            &plans,
            &ProjectCredentials {
                environments: Some(Vec::new()),
                ..ProjectCredentials::default()
            },
            "proj-1",
        );
        assert!(
            missing.errors[0]
                .contains("names environment 'beta', which project proj-1 does not have"),
            "{:?}",
            missing.errors
        );
        // Without the listing, the key is a note.
        let unlisted = check_credentials(&config, &plans, &ProjectCredentials::default(), "p");
        assert!(unlisted.errors.is_empty());
        assert_eq!(unlisted.notes.len(), 2, "{:?}", unlisted.notes);
    }

    #[test]
    fn a_google_play_upload_needs_an_account_from_the_file_the_app_or_the_pipeline() {
        let config = parse_repository_config(
            "version: 2
workflows:
  file: { targets: { android: { build: x, publish: { play: { track: internal } } } } }
  track: { targets: { android: { build: x, publish: { environment: beta } } } }
  ios: { targets: { ios: { build: x, publish: { environment: store } } } }
  names: { targets: { android: { build: x, publish: { play: { track: internal, service_account: OWN } } } } }
",
        )
        .unwrap();
        let plans = plan_every_workflow(&config).unwrap();
        let stores = |google_play| -> ProjectStoresResponse {
            serde_json::from_value(serde_json::json!({
                "project_id": "proj-1", "google_play": google_play, "app_store": null, "uploads": [],
                "overrides": [
                    { "pipeline_id": "ios", "pipeline_name": "iOS", "store": "app_store", "detail": "" },
                    { "pipeline_id": "old", "pipeline_name": "Old", "store": "google_play", "detail": "" },
                ],
            }))
            .unwrap()
        };
        let connected = |present| {
            serde_json::json!({
                "service_account_secret": "PLAY", "service_account_secret_present": present, "shared": false,
                "status": { "reading": false }, "updated_at": 0,
            })
        };
        let check = |stores: &ProjectStoresResponse, pipeline, secret: &str, enabled| {
            let secrets = BTreeSet::from(["OWN".to_string(), secret.to_string()]);
            let project = ProjectCredentials {
                store_gaps: store_gaps(stores, pipeline, &secrets, false)
                    .into_iter()
                    .filter(|gap| gap.store == PublishStore::GooglePlay)
                    .collect(),
                secrets,
                instance_listed: true,
                environments: Some(vec![
                    ("beta".into(), ReleaseStore::GooglePlay),
                    ("store".into(), ReleaseStore::AppStore),
                ]),
                workflow_settings: ["file", "track"]
                    .map(|workflow| PipelineWorkflowSettings {
                        workflow: workflow.to_string(),
                        publish_enabled: enabled,
                        ..PipelineWorkflowSettings::default()
                    })
                    .into(),
                ..ProjectCredentials::default()
            };
            let outcome = check_credentials(&config, &plans, &project, "proj-1");
            (outcome.errors, outcome.notes)
        };
        let fine = (Vec::new(), Vec::new());

        let none = stores(serde_json::Value::Null);
        let (errors, notes) = check(&none, Some("ios"), "", None);
        assert_eq!(
            errors,
            [
                "workflows.file.targets.android.publish.play has no account to upload with: the app has no Google Play account connected; connect Google Play on the app's Releases tab",
                "workflows.track.targets.android.publish.environment has no account to upload with: the app has no Google Play account connected; connect Google Play on the app's Releases tab",
            ]
        );
        assert!(notes.is_empty());
        assert_eq!(check(&none, Some("ios"), "", Some(false)), fine);
        assert_eq!(check(&none, Some("old"), "", None), fine);
        // No pipeline named, and one of them would upload.
        let (errors, notes) = check(&none, None, "", None);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("of their own: Old."), "{notes:?}");

        assert_eq!(check(&stores(connected(true)), Some("ios"), "", None), fine);
        let gone = stores(connected(false));
        let (errors, _) = check(&gone, Some("ios"), "", None);
        assert!(errors[0].contains("the key 'PLAY'"), "{errors:?}");
        // The pipeline has a secret of that name.
        assert_eq!(check(&gone, Some("ios"), "PLAY", None), fine);
    }

    #[test]
    fn an_app_store_upload_needs_the_apps_or_the_pipelines_key() {
        let config = parse_repository_config(
            "version: 2
workflows:
  file: { targets: { ios: { build: x, publish: { app_store: { destination: testflight } } } } }
  track: { targets: { ios: { build: x, publish: { environment: store } } } }
  group: { targets: { ios: { build: x, publish: { testflight: { group: QA } } } } }
  both: { targets: { android: { build: x }, ios: { build: x, publish: { app_store: { destination: testflight } } } } }
",
        )
        .unwrap();
        let plans = plan_every_workflow(&config).unwrap();
        let mut stores: ProjectStoresResponse = serde_json::from_value(serde_json::json!({
            "project_id": "proj-1", "uploads": [], "overrides": [
                { "pipeline_id": "own", "pipeline_name": "Own", "store": "app_store", "detail": "" },
                { "pipeline_id": "play", "pipeline_name": "Play", "store": "google_play", "detail": "" },
            ],
        }))
        .unwrap();
        let check = |stores: &ProjectStoresResponse, pipeline, mac_connected, off: &[&str]| {
            let project = ProjectCredentials {
                store_gaps: store_gaps(stores, pipeline, &BTreeSet::new(), false),
                environments: Some(vec![("store".into(), ReleaseStore::AppStore)]),
                mac_connected,
                uploads_off: off.iter().map(|w| (w.to_string(), "Own".into())).collect(),
                ..ProjectCredentials::default()
            };
            let outcome = check_credentials(&config, &plans, &project, "proj-1");
            let named = |found: &[String]| -> Vec<String> {
                let workflow = |said: &String| said.split('.').nth(1).unwrap().to_string();
                let mut named: Vec<_> = found.iter().map(workflow).collect();
                named.sort();
                named
            };
            (named(&outcome.errors), named(&outcome.notes))
        };
        let all = ["both", "file", "group", "track"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            check(&stores, Some("play"), true, &[]),
            (all.clone(), Vec::new())
        );
        // Without a Mac, the build of both platforms leaves iOS out.
        assert_eq!(
            check(&stores, Some("play"), false, &[]),
            (all[1..].to_vec(), all[..1].to_vec())
        );
        assert_eq!(
            check(&stores, Some("own"), true, &[]),
            (Vec::new(), Vec::new())
        );
        assert_eq!(check(&stores, None, true, &[]), (Vec::new(), all.clone()));
        stores.overrides.clear();
        assert_eq!(check(&stores, None, true, &[]), (all, Vec::new()));
        // A pipeline that turns the workflow's uploads off needs no account.
        let (errors, notes) = check(&stores, None, true, &["file"]);
        assert_eq!((errors.len(), notes), (3, vec!["file".to_string()]));
    }
}
