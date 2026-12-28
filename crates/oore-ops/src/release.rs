//! Store releases: read them, drive them, and promote a build into another
//! track.

use clap::builder::{PossibleValuesParser, TypedValueParser};
use oore_contract::{
    BuildDetailResponse, CreatePromotionRequest, EnvironmentPromotion,
    ListProjectEnvironmentsResponse, ListReleasesResponse, ProjectEnvironment, PromotionState,
    Release, ReleaseAction, ReleaseActionRequest, ReleaseDetailResponse, ReleaseHealth,
    ReleaseState, ReleaseStore,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::api::{OpError, Request};
use crate::app::{self, same_name};
use crate::args::{Bounded, Id, Percent};
use crate::text::{filled, percent, render_table, time};
use crate::{Act, Command, Cx, Effect, Failure, Meta, Op, Plan, build, exit};

fn state_parser() -> impl TypedValueParser<Value = ReleaseState> {
    PossibleValuesParser::new([
        "uploading",
        "processing",
        "blocked",
        "in-review",
        "approved",
        "rejected",
        "rolling",
        "paused",
        "halted",
        "complete",
        "failed",
    ])
    .try_map(|state| state.replace('-', "_").parse::<ReleaseState>())
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListReleases {
    /// Only this app's releases. Takes a name or an ID.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    pub app: Option<Id>,

    /// Only releases of this build, by ID or number (12 or Kite#12).
    #[arg(long = "build", value_name = "BUILD")]
    pub build_id: Option<Id>,

    /// Only releases in this state.
    #[arg(long, value_parser = state_parser())]
    pub state: Option<ReleaseState>,

    /// How many to list, newest first.
    #[arg(long, default_value_t)]
    #[serde(default)]
    pub limit: Bounded<1, 200, 20>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReleasesView {
    pub releases: Vec<ReleaseView>,
    /// How many there are without the limit.
    pub total: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReleaseView {
    pub id: String,
    pub project_id: String,
    pub project_name: Option<String>,
    pub platform: String,
    pub store: ReleaseStore,
    pub track: String,
    pub environment_name: Option<String>,
    pub state: ReleaseState,
    pub state_reason: Option<String>,
    pub store_status: Option<String>,
    pub store_error: Option<String>,
    pub version_name: Option<String>,
    pub version_code: Option<i64>,
    pub build_id: Option<String>,
    pub build_number: Option<i64>,
    pub rollout_percent: f64,
    pub next_percent: Option<f64>,
    pub next_step_at: Option<i64>,
    pub awaiting_approval: bool,
    pub health: ReleaseHealth,
    pub crash_rate: Option<f64>,
    pub allowed_actions: Vec<ReleaseAction>,
    pub console_url: Option<String>,
    pub updated_at: i64,
}

/// In percent, without the noise of floating point.
fn in_percent(fraction: f64) -> f64 {
    (fraction * 10_000.0).round() / 100.0
}

impl From<Release> for ReleaseView {
    fn from(release: Release) -> Self {
        Self {
            id: release.id,
            project_id: release.project_id,
            project_name: release.project_name,
            platform: release.platform,
            store: release.store,
            track: release.track,
            environment_name: release.environment_name,
            state: release.state,
            state_reason: release.state_reason,
            store_status: release.store_status,
            store_error: release.store_error,
            version_name: release.version_name,
            version_code: release.version_code,
            build_id: release.build_id,
            build_number: release.build_number,
            rollout_percent: in_percent(release.rollout_fraction),
            next_percent: release.next_fraction.map(in_percent),
            next_step_at: release.next_step_at,
            awaiting_approval: release.awaiting_approval,
            health: release.health,
            crash_rate: release.crash_rate,
            allowed_actions: release.allowed_actions,
            console_url: release.console_url,
            updated_at: release.updated_at,
        }
    }
}

impl Op for ListReleases {
    const META: Meta = Meta {
        tool: "list_releases",
        command: Command::Is("release list"),
        title: "List store releases",
        about: "List store releases, newest first.",
        for_agents: "allowed_actions says what can be done with each now.",
        calls: build::calls_to_find_a_build!["list_releases"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = ListReleasesResponse;
    type View = ReleasesView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        let app = app::resolve_id(cx.api, self.app.as_ref()).await?;
        let build = match &self.build_id {
            Some(build) => Some(build::resolve(cx, build).await?),
            None => None,
        };
        let request = Request::get(&["v1", "releases"], "release list")
            .query("limit", self.limit)
            .maybe("project_id", app)
            .maybe("build_id", build)
            .maybe("state", self.state);
        cx.api.read(request).await
    }

    fn view(&self, out: Self::Out) -> ReleasesView {
        ReleasesView {
            releases: out.releases.into_iter().map(Into::into).collect(),
            total: out.total,
        }
    }

    fn text(&self, out: &Self::Out) -> String {
        if out.releases.is_empty() {
            return "No releases.\n".into();
        }
        let rows: Vec<Vec<String>> = out
            .releases
            .iter()
            .map(|release| {
                let app = release.project_name.as_ref().unwrap_or(&release.project_id);
                let track = release.environment_name.as_ref().unwrap_or(&release.track);
                vec![
                    release.id.clone(),
                    app.clone(),
                    format!("{} {track}", release.store),
                    release.version_name.clone().unwrap_or_else(|| "-".into()),
                    release.state.to_string(),
                    percent(release.rollout_fraction),
                    time(release.updated_at),
                ]
            })
            .collect();
        let header = [
            "ID", "APP", "TRACK", "VERSION", "STATE", "ROLLOUT", "UPDATED",
        ];
        let mut text = render_table(&header, &rows);
        if out.total > i64::from(self.limit.get()) {
            text.push_str(&format!(
                "Showing {} of {}. Use --limit for more.\n",
                rows.len(),
                out.total
            ));
        }
        text
    }
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRelease {
    /// The release's ID.
    pub release_id: Id,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReleaseDetailView {
    #[serde(flatten)]
    pub release: ReleaseView,
    /// The last changes, newest first.
    pub recent_history: Vec<ReleaseChange>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReleaseChange {
    pub at: i64,
    pub to_state: ReleaseState,
    pub to_percent: Option<f64>,
    pub actor_email: Option<String>,
    pub reason: Option<String>,
}

impl Op for ShowRelease {
    const META: Meta = Meta {
        tool: "get_release",
        command: Command::Is("release show"),
        title: "Get a store release",
        about: "Show a release, its history and the actions it allows now.",
        for_agents: "",
        calls: &["get_release"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = ReleaseDetailResponse;
    type View = ReleaseDetailView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        lookup(cx, &self.release_id).await
    }

    fn view(&self, out: Self::Out) -> ReleaseDetailView {
        ReleaseDetailView {
            release: out.release.into(),
            recent_history: out
                .history
                .into_iter()
                .rev()
                .take(5)
                .map(|entry| ReleaseChange {
                    at: entry.at,
                    to_state: entry.to_state,
                    to_percent: entry.to_fraction.map(in_percent),
                    actor_email: entry.actor_email,
                    reason: entry.reason,
                })
                .collect(),
        }
    }

    fn text(&self, out: &Self::Out) -> String {
        let release = &out.release;
        let app = release.project_name.as_ref().unwrap_or(&release.project_id);
        let version = release.version_name.as_deref().unwrap_or("");
        let reason = match &release.state_reason {
            Some(reason) => format!(", {reason}"),
            None => String::new(),
        };
        let mut lines = vec![
            format!("Release {} of {app} {version}", release.id),
            format!(
                "  Store:   {} {} ({})",
                release.store, release.track, release.platform
            ),
            format!("  State:   {}{reason}", release.state),
            format!("  Rollout: {}", percent(release.rollout_fraction)),
        ];
        if let Some(error) = &release.store_error {
            lines.push(format!("  Store said: {error}"));
        }
        if release.awaiting_approval {
            lines.push("  Waiting for approval.".into());
        }
        let actions: Vec<String> = release
            .allowed_actions
            .iter()
            .map(|action| action.as_str().replace('_', "-"))
            .collect();
        lines.push(match actions.is_empty() {
            true => "  Allowed now: nothing".into(),
            false => format!("  Allowed now: {}", actions.join(", ")),
        });
        if let Some(url) = &release.console_url {
            lines.push(format!("  Console: {url}"));
        }
        if !out.history.is_empty() {
            lines.push("\nHistory:".into());
        }
        for entry in &out.history {
            let actor = match &entry.actor_email {
                Some(actor) => format!(" by {actor}"),
                None => String::new(),
            };
            lines.push(format!("  {}  {}{actor}", time(entry.at), entry.to_state));
        }
        lines.join("\n") + "\n"
    }
}

async fn lookup(cx: &Cx<'_>, id: &Id) -> Result<ReleaseDetailResponse, OpError> {
    let path = ["v1", "releases", id.as_str()];
    cx.api.read(Request::get(&path, "release lookup")).await
}

/// A release after an action on it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChangedReleaseView {
    pub id: String,
    pub state: ReleaseState,
    pub rollout_percent: f64,
    pub awaiting_approval: bool,
    pub allowed_actions: Vec<ReleaseAction>,
    pub next: &'static str,
}

impl From<Release> for ChangedReleaseView {
    fn from(release: Release) -> Self {
        Self {
            id: release.id,
            state: release.state,
            rollout_percent: in_percent(release.rollout_fraction),
            awaiting_approval: release.awaiting_approval,
            allowed_actions: release.allowed_actions,
            next: "The store can take a few minutes to show it. Check with get_release.",
        }
    }
}

async fn plan_action(
    cx: &Cx<'_>,
    preview: bool,
    action: ReleaseAction,
    id: &Id,
    body: ReleaseActionRequest,
    (what, question): (&'static str, String),
) -> Result<Plan, OpError> {
    let path = ["v1", "releases", id.as_str(), action.as_str()];
    let mut state = Map::new();
    if preview {
        let release = lookup(cx, id).await?.release;
        state.insert("state".into(), json!(release.state));
        let allowed = release.allowed_actions.contains(&action);
        state.insert("allowed".into(), json!(allowed));
        state.insert("allowed_actions".into(), json!(release.allowed_actions));
    }
    Ok(Plan {
        question,
        request: Request::post(&path, what).body(&body),
        state,
    })
}

/// The actions on a release. They differ in their name and what they say,
/// and `raise` in the share of users it takes.
macro_rules! release_action {
    (
        $name:ident, $action:ident, $what:literal, $question:literal,
        tool: $tool:literal,
        command: $command:literal,
        call: $call:literal,
        effect: $effect:ident,
        title: $title:literal,
        about: $about:literal,
        for_agents: $for_agents:literal,
        $(percent: $percent:ident,)?
    ) => {
        #[derive(Debug, clap::Args, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            /// The release's ID.
            pub release_id: Id,

            $(
                /// Percent of users to raise to, above 0 and up to 100.
                #[arg(long = "to", value_name = "PERCENT")]
                pub $percent: Percent,
            )?

            /// Why, recorded in the release's history.
            #[arg(long)]
            pub reason: Option<String>,

            /// Send the same key when retrying, so it runs once.
            #[arg(long, value_name = "KEY")]
            pub idempotency_key: Option<String>,
        }

        impl Act for $name {
            async fn plan(&self, cx: &Cx<'_>, preview: bool) -> Result<Plan, OpError> {
                #[allow(unused_mut)]
                let mut body = ReleaseActionRequest {
                    reason: filled(self.reason.as_deref()).map(str::to_string),
                    ..Default::default()
                };
                #[allow(unused_mut)]
                let mut question = format!(concat!($question, " {}"), self.release_id.as_str());
                $(
                    body.fraction = Some(self.$percent.fraction());
                    question.push_str(&format!(" to {}", percent(self.$percent.fraction())));
                )?
                question.push('?');
                let names = ($what, question);
                let mut plan =
                    plan_action(cx, preview, ReleaseAction::$action, &self.release_id, body, names)
                        .await?;
                plan.request = plan.request.once(self.idempotency_key.as_deref());
                Ok(plan)
            }
        }

        impl Op for $name {
            const META: Meta = Meta {
                tool: $tool,
                command: Command::Is($command),
                title: $title,
                about: $about,
                for_agents: $for_agents,
                calls: &[$call],
                effect: Effect::$effect,
                destructive: true,
                idempotent: false,
            };
            type Out = Release;
            type View = ChangedReleaseView;

            async fn run(&self, cx: &Cx<'_>) -> Result<Release, OpError> {
                let plan = self.plan(cx, false).await?;
                cx.api.read(plan.request).await
            }

            fn view(&self, out: Release) -> ChangedReleaseView {
                out.into()
            }

            fn text(&self, out: &Release) -> String {
                let rollout = percent(out.rollout_fraction);
                format!("Done. Release {} is {} at {rollout}.\n", out.id, out.state)
            }
        }
    };
}

release_action! {
    PauseRelease, Pause, "release pause", "Pause release",
    tool: "pause_release",
    command: "release pause",
    call: "pause_release",
    effect: ReleaseOperate,
    title: "Pause a store release",
    about: "Pause a staged rollout. Needs release_operate.",
    for_agents: "Nobody new gets the update until it is resumed.",
}

release_action! {
    HaltRelease, Halt, "release halt", "Halt release",
    tool: "halt_release",
    command: "release halt",
    call: "halt_release",
    effect: ReleaseOperate,
    title: "Halt a store release",
    about: "Halt a release at the store. Needs release_operate.",
    for_agents: "For an update that is hurting users; give a reason.",
}

release_action! {
    ResumeRelease, Resume, "release resume", "Resume release",
    tool: "resume_release",
    command: "release resume",
    call: "resume_release",
    effect: ReleaseManage,
    title: "Resume a store release",
    about: "Resume a paused or halted rollout. Needs release_manage.",
    for_agents: "",
}

release_action! {
    RaiseRelease, Raise, "release raise", "Raise release",
    tool: "update_rollout",
    command: "release raise",
    call: "raise_release",
    effect: ReleaseManage,
    title: "Update a rollout",
    about: "Raise a staged rollout to a percentage. Needs release_manage.",
    for_agents: "next_percent of get_release is its next planned step.",
    percent: percent,
}

release_action! {
    CompleteRelease, Complete, "release complete", "Complete release",
    tool: "complete_release",
    command: "release complete",
    call: "complete_release",
    effect: ReleaseManage,
    title: "Complete a release",
    about: "Roll out to everyone and finish the release. Needs release_manage.",
    for_agents: "",
}

release_action! {
    ApproveRelease, Approve, "release approve", "Approve release",
    tool: "approve_release",
    command: "release approve",
    call: "approve_release",
    effect: ReleaseManage,
    title: "Approve a release",
    about: "Approve a release that waits for approval. Needs release_manage.",
    for_agents: "It then goes to the store.",
}

release_action! {
    ReleaseNow, ReleaseNow, "release release now", "Release the approved version now:",
    tool: "release_now",
    command: "release release-now",
    call: "release_now_release",
    effect: ReleaseManage,
    title: "Release an approved version",
    about: "Release an approved App Store version now. Needs release_manage.",
    for_agents: "",
}

release_action! {
    RetryRelease, Retry, "release retry", "Retry release",
    tool: "retry_release",
    command: "release retry",
    call: "retry_release",
    effect: ReleaseOperate,
    title: "Retry a release",
    about: "Retry a release the store refused or that failed. Needs release_operate.",
    for_agents: "",
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromoteBuild {
    /// The build whose release to promote: its ID, number (12 or Kite#12) or
    /// latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Track to promote into, by name, key or ID, such as production.
    #[arg(long = "to", value_name = "TRACK")]
    pub track: Id,

    /// Why, recorded in the release's history.
    #[arg(long)]
    pub reason: Option<String>,

    /// Send the same key when retrying, so it runs once.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PromotionView {
    pub id: String,
    pub state: PromotionState,
    pub build_id: String,
    pub environment_name: String,
    /// The release it made, once completed.
    pub release_id: Option<String>,
    pub error: Option<String>,
    pub next: &'static str,
}

impl Act for PromoteBuild {
    async fn plan(&self, cx: &Cx<'_>, _preview: bool) -> Result<Plan, OpError> {
        let build_id = &build::resolve(cx, &self.build_id).await?;
        let build = Request::get(&["v1", "builds", build_id], "build lookup");
        let app = cx.api.read::<BuildDetailResponse>(build).await?;
        let app = app.build.project_id;
        let tracks = Request::get(&["v1", "projects", &app, "environments"], "track list");
        let tracks: ListProjectEnvironmentsResponse = cx.api.read(tracks).await?;
        let track = find_track(tracks.environments, self.track.as_str())?;
        let request = Request::post(&["v1", "projects", &app, "promotions"], "promote")
            .body(&CreatePromotionRequest {
                build_id: build_id.to_string(),
                environment_id: track.id,
                reason: filled(self.reason.as_deref()).map(str::to_string),
            })
            .once(self.idempotency_key.as_deref());
        Ok(Plan {
            question: format!(
                "Promote build {build_id} to {} ({} {})?",
                track.name, track.store, track.track
            ),
            request,
            state: Map::from_iter([
                ("track".to_string(), Value::String(track.name)),
                ("promotable".to_string(), Value::Bool(track.promotable)),
                (
                    "approval_required".to_string(),
                    Value::Bool(track.approval_required),
                ),
            ]),
        })
    }
}

impl Op for PromoteBuild {
    const META: Meta = Meta {
        tool: "promote_build",
        command: Command::Is("promote"),
        title: "Promote a build",
        about: "Promote a build's release into another track. Needs release_manage.",
        for_agents: "Into production, this can publish it to the store.",
        calls: build::calls_to_find_a_build![
            "get_build",
            "list_project_environments",
            "promote_build",
        ],
        effect: Effect::ReleaseManage,
        destructive: true,
        idempotent: false,
    };
    type Out = EnvironmentPromotion;
    type View = PromotionView;

    async fn run(&self, cx: &Cx<'_>) -> Result<EnvironmentPromotion, OpError> {
        let plan = self.plan(cx, false).await?;
        cx.api.read(plan.request).await
    }

    fn view(&self, out: EnvironmentPromotion) -> PromotionView {
        PromotionView {
            next: match out.state {
                PromotionState::Pending => "It waits for a person to approve it in Oore.",
                _ => "Follow the release with get_release or list_releases.",
            },
            id: out.id,
            state: out.state,
            build_id: out.build_id,
            environment_name: out.environment_name,
            release_id: out.release_id,
            error: out.error,
        }
    }

    fn text(&self, out: &EnvironmentPromotion) -> String {
        let state = match out.state {
            PromotionState::Pending => "waiting for approval",
            state => state.as_str(),
        };
        let track = &out.environment_name;
        format!("Promotion {} to {track} is {state}.\n", out.id)
    }

    /// A person must approve it: blocked, as other work that waits.
    fn failure(&self, out: &EnvironmentPromotion) -> Option<Failure> {
        (out.state == PromotionState::Pending).then(|| Failure {
            exit: exit::BLOCKED,
            code: "waiting_for_approval",
            message: format!("promotion {} is waiting for approval", out.id),
        })
    }
}

/// The track with this ID, or else this key or name, or else the only one
/// on this store track.
fn find_track(
    mut tracks: Vec<ProjectEnvironment>,
    wanted: &str,
) -> Result<ProjectEnvironment, OpError> {
    let named = |track: &ProjectEnvironment| same_name(&track.name, wanted);
    let exact = |track: &ProjectEnvironment| track.id == wanted || same_name(&track.key, wanted);
    if !tracks.iter().any(exact) && tracks.iter().filter(|track| named(track)).count() > 1 {
        let keys: Vec<&str> = tracks
            .iter()
            .filter(|track| named(track))
            .map(|track| track.key.as_str())
            .collect();
        return Err(OpError::new(
            "ambiguous_name",
            format!("the app has more than one track named {wanted}"),
        )
        .with_hint(format!("Use the track's key: {}", keys.join(", "))));
    }
    let on_store_track = |track: &ProjectEnvironment| same_name(&track.track, wanted);
    let at = tracks
        .iter()
        .position(|track| track.id == wanted)
        .or_else(|| tracks.iter().position(exact))
        .or_else(|| tracks.iter().position(named))
        .or_else(|| {
            let only = tracks.iter().filter(|track| on_store_track(track)).count() == 1;
            only.then(|| tracks.iter().position(on_store_track))?
        });
    if let Some(at) = at {
        return Ok(tracks.swap_remove(at));
    }
    let error = OpError::not_found(format!("the app has no track named {wanted}"));
    let names: Vec<&str> = tracks.iter().map(|track| track.name.as_str()).collect();
    Err(match names.is_empty() {
        true => error,
        false => error.with_hint(format!("Tracks: {}", names.join(", "))),
    })
}
