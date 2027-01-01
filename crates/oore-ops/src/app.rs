//! Apps, which the API calls projects, and finding one by its name.

use oore_contract::{
    BuildPlatform, ListProjectsResponse, Project, ProjectDetailResponse, ProjectRole,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::{Api, OpError, Request};
use crate::text::{ago, filled, render_table};
use crate::{Command, Cx, Effect, Meta, Op};

/// Page size for the lists read to the end.
pub(crate) const PAGE: usize = 100;

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListApps {
    /// Only apps whose name or repository contains this text.
    #[arg(long)]
    pub search: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Apps {
    pub projects: Vec<Project>,
    pub total: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AppsView {
    pub apps: Vec<AppView>,
    pub total: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AppView {
    pub id: String,
    pub name: String,
    pub platforms: Vec<BuildPlatform>,
    pub repository_full_name: Option<String>,
    pub default_branch: Option<String>,
    pub live_version: Option<String>,
    pub last_build_at: Option<i64>,
    pub current_user_role: ProjectRole,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[schemars(default)]
    pub favorite: bool,
}

impl Op for ListApps {
    const META: Meta = Meta {
        tool: "list_apps",
        command: Command::Is("app list"),
        title: "List apps",
        about: "List apps, with the ID first.",
        for_agents: "The API calls an app a project.",
        calls: &["list_projects"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = Apps;
    type View = AppsView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Apps, OpError> {
        let projects = list(cx.api, filled(self.search.as_deref())).await?;
        Ok(Apps {
            total: projects.len(),
            projects,
        })
    }

    fn view(&self, out: Apps) -> AppsView {
        AppsView {
            total: out.total,
            apps: out
                .projects
                .into_iter()
                .map(|project| AppView {
                    id: project.id,
                    name: project.name,
                    platforms: project.platforms,
                    repository_full_name: project.repository_full_name,
                    default_branch: project.default_branch,
                    live_version: project.live_version,
                    last_build_at: project.last_build_at,
                    current_user_role: project.current_user_role,
                    favorite: project.is_favorite,
                })
                .collect(),
        }
    }

    fn text(&self, out: &Apps) -> String {
        if out.projects.is_empty() {
            return "No apps.\n".into();
        }
        let rows: Vec<Vec<String>> = out
            .projects
            .iter()
            .map(|project| {
                vec![
                    project.id.clone(),
                    project.name.clone(),
                    project.repository_full_name.clone().unwrap_or_default(),
                    project.last_build_at.map(ago).unwrap_or_default(),
                ]
            })
            .collect();
        render_table(&["ID", "APP", "REPOSITORY", "LAST BUILD"], &rows)
    }
}

pub(crate) async fn list(api: &dyn Api, search: Option<&str>) -> Result<Vec<Project>, OpError> {
    let mut projects = Vec::new();
    loop {
        let mut request = Request::get(&["v1", "projects"], "app listing")
            .query("limit", PAGE)
            .query("offset", projects.len());
        if let Some(search) = search {
            request = request.query("search", search);
        }
        let page: ListProjectsResponse = api.read(request).await?;
        let done = page.projects.len() < PAGE
            || projects.len() + page.projects.len() >= usize::try_from(page.total).unwrap_or(0);
        projects.extend(page.projects);
        if done {
            return Ok(projects);
        }
    }
}

/// The app with this ID, or else with this name or repository.
pub async fn resolve(api: &dyn Api, value: &str) -> Result<Project, OpError> {
    let value = value.trim();
    let by_id = Request::get(&["v1", "projects", value], "app lookup");
    if let Some(detail) = api
        .read_if_supported::<ProjectDetailResponse>(by_id)
        .await?
    {
        return Ok(detail.project);
    }
    let candidates = list(api, Some(value)).await?;
    let mut matches: Vec<Project> = candidates
        .iter()
        .filter(|project| same_name(&project.name, value))
        .cloned()
        .collect();
    if matches.is_empty() {
        matches = candidates
            .into_iter()
            .filter(|project| {
                project.repository_full_name.as_deref().is_some_and(|repo| {
                    same_name(repo, value)
                        || repo
                            .rsplit_once('/')
                            .is_some_and(|(_, name)| same_name(name, value))
                })
            })
            .collect();
    }
    pick_one(
        "app",
        value,
        matches,
        |project| format!("{}  {}", project.id, project.name),
        "[list_apps]",
        "Pass the app's ID instead.",
    )
}

/// The app that is built from `repository`, such as `zerodha/kite`. An app
/// that only has the name of the repository is another app.
pub async fn of_repository(api: &dyn Api, repository: &str) -> Result<Option<Project>, OpError> {
    let mut apps = list(api, Some(repository)).await?;
    apps.retain(|app| {
        let full_name = app.repository_full_name.as_deref();
        full_name.is_some_and(|full_name| same_name(full_name, repository))
    });
    if apps.len() < 2 {
        return Ok(apps.pop());
    }
    let count = apps.len();
    let names: String = apps.iter().map(|app| format!("\n  {}", app.name)).collect();
    Err(OpError::new(
        "ambiguous_name",
        format!("{count} apps are built from {repository}:{names}"),
    )
    .with_hint("Name one of them."))
}

/// The app, when there is just one.
pub async fn only(api: &dyn Api) -> Result<Option<Project>, OpError> {
    let mut apps = list(api, None).await?;
    Ok(apps.pop().filter(|_| apps.is_empty()))
}

/// The app of the repository the caller works in, when it is known and is an
/// app here.
pub(crate) async fn here(cx: &Cx<'_>) -> Result<Option<Project>, OpError> {
    let Some(repository) = cx.here else {
        return Ok(None);
    };
    match of_repository(cx.api, repository).await {
        // Not every token may list the apps.
        Err(error) if error.status == Some(403) => Ok(None),
        found => found,
    }
}

/// The ID of the app that `value` names, when one is named.
pub(crate) async fn resolve_id(
    api: &dyn Api,
    value: Option<&crate::args::Id>,
) -> Result<Option<String>, OpError> {
    match value {
        Some(value) => Ok(Some(resolve(api, value.as_str()).await?.id)),
        None => Ok(None),
    }
}

pub(crate) fn same_name(left: &str, right: &str) -> bool {
    left.trim().eq_ignore_ascii_case(right.trim())
}

/// The one match, or an error that lists the matches with their IDs.
pub fn pick_one<T>(
    kind: &str,
    value: &str,
    mut matches: Vec<T>,
    describe: impl Fn(&T) -> String,
    list_with: &str,
    ambiguous_hint: &str,
) -> Result<T, OpError> {
    match matches.len() {
        0 => Err(
            OpError::not_found(format!("no {kind} has the ID or name '{value}'"))
                .with_hint(format!("List them with {list_with}.")),
        ),
        1 => Ok(matches.remove(0)),
        count => {
            let listed: String = matches
                .iter()
                .map(|item| format!("\n  {}", describe(item)))
                .collect();
            Err(OpError::new(
                "ambiguous_name",
                format!("{count} {kind}s are named '{value}':{listed}"),
            )
            .with_hint(ambiguous_hint))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{BoxFuture, build};

    /// Apps with their repositories, which the daemon finds by either.
    struct Apps(&'static [(&'static str, &'static str)]);

    impl Api for Apps {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Value, OpError>> {
            assert!(request.target().contains("/projects?"), "{request:?}");
            let projects: Vec<Value> = self
                .0
                .iter()
                .map(|(name, repository)| {
                    json!({
                        "id": name, "name": name, "repository_full_name": repository,
                        "settings": {}, "created_by": "u1", "created_at": 0, "updated_at": 0,
                        "current_user_role": "maintainer",
                    })
                })
                .collect();
            let answer = json!({"total": projects.len(), "projects": projects});
            Box::pin(std::future::ready(Ok(answer)))
        }
    }

    fn cx(api: &Apps) -> Cx<'_> {
        Cx {
            api,
            longest_wait: None,
            poll: std::time::Duration::ZERO,
            here: Some("acme/kite"),
            report: &|_, _| Ok(()),
        }
    }

    #[tokio::test]
    async fn only_answers_when_there_is_one_app() {
        let one = Apps(&[("Kite", "acme/kite")]);
        assert_eq!(only(&one).await.unwrap().unwrap().id, "Kite");
        let two = Apps(&[("Kite", "acme/kite"), ("Coin", "acme/coin")]);
        assert!(only(&two).await.unwrap().is_none());
        assert!(only(&Apps(&[])).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_folder_means_the_one_app_of_its_repository() {
        // An app that is called like the repository is not that app.
        let apps = Apps(&[("acme/kite", "acme/other"), ("Kite", "Acme/Kite")]);
        assert_eq!(here(&cx(&apps)).await.unwrap().unwrap().id, "Kite");

        let fork = Apps(&[("Kite", "someone/kite")]);
        assert!(here(&cx(&fork)).await.unwrap().is_none());

        let monorepo = Apps(&[("Kite", "acme/kite"), ("Coin", "acme/kite")]);
        let error = here(&cx(&monorepo)).await.unwrap_err();
        assert_eq!(error.code, "ambiguous_name");
    }

    #[tokio::test]
    async fn latest_never_ends_a_build_of_some_other_app() {
        let others = Apps(&[("Coin", "acme/coin")]);
        let latest = crate::args::Id::from("latest");
        let error = build::resolve_to_end(&cx(&others), &latest).await;
        assert_eq!(error.unwrap_err().code, "app_required");
    }

    #[test]
    fn a_name_must_match_exactly_one() {
        let pick = |matches: Vec<&'static str>| {
            pick_one(
                "pipeline",
                "Release",
                matches,
                |item| item.to_string(),
                "[list_pipelines]",
                "Name the app too.",
            )
        };
        assert_eq!(pick(vec!["a"]).unwrap(), "a");

        let none = pick(vec![]).unwrap_err();
        assert_eq!(none.code, "not_found");
        assert_eq!(none.hint.unwrap(), "List them with [list_pipelines].");

        let two = pick(vec!["pl1  Release (app Coin)", "pl2  Release (app Kite)"]).unwrap_err();
        assert_eq!(two.code, "ambiguous_name");
        assert!(
            two.message
                .contains("\n  pl1  Release (app Coin)\n  pl2  Release (app Kite)")
        );
        assert_eq!(two.hint.unwrap(), "Name the app too.");
    }
}
