//! Which build a person means: its ID, its number, or the newest one.

use oore_contract::{Build, ListBuildsResponse};

use crate::api::{OpError, Request};
use crate::args::Id;
use crate::{Cx, app};

/// What finding a build by its number may call.
macro_rules! calls_to_find_a_build {
    ($($more:literal),* $(,)?) => {
        &["list_builds", "get_project", "list_projects", $($more),*]
    };
}
pub(crate) use calls_to_find_a_build;

const LATEST: &str = "latest";

/// A build named the way Oore shows it: `12`, `#12`, `Kite#12` or `latest`.
#[derive(Debug, PartialEq, Eq)]
struct Shown<'a> {
    app: Option<&'a str>,
    /// `None` for the newest build.
    number: Option<i64>,
}

const NEWEST_OF_ALL: Shown<'_> = Shown {
    app: None,
    number: None,
};

fn parse(value: &str) -> Option<Shown<'_>> {
    let (app, build) = match value.rsplit_once('#').or_else(|| value.rsplit_once('/')) {
        Some((app, build)) => (Some(app.trim_end_matches('/').trim()), build),
        None => (None, value),
    };
    let build = build.trim();
    let number = match build.eq_ignore_ascii_case(LATEST) {
        true => None,
        false if build.bytes().all(|byte| byte.is_ascii_digit()) => Some(build.parse().ok()?),
        false => return None,
    };
    Some(Shown {
        app: app.filter(|app| !app.is_empty()),
        number,
    })
}

/// The ID of the build that `value` names. Anything that is not a number or
/// `latest` is taken for an ID, without asking the API.
pub(crate) async fn resolve(cx: &Cx<'_>, value: &Id) -> Result<String, OpError> {
    let value = value.as_str();
    let Some(shown) = parse(value) else {
        return Ok(value.to_string());
    };
    let app = match shown.app {
        Some(name) => Some(app::resolve(cx.api, name).await?),
        None => app::here(cx).await?,
    };
    let request = Request::get(&["v1", "builds"], "build lookup")
        .maybe("project_id", app.as_ref().map(|app| &app.id));
    let request = match shown.number {
        Some(number) => request.query("q", format!("#{number}")).query("limit", 200),
        None => request.query("limit", 1),
    };
    let mut found: ListBuildsResponse = cx.api.read(request).await?;
    if let Some(number) = shown.number {
        found.builds.retain(|build| build.build_number == number);
    }
    let whose = match &app {
        Some(app) => format!("{} has", app.name),
        None => "there is".to_string(),
    };
    match found.builds.as_slice() {
        [build] => Ok(build.id.clone()),
        [] => Err(OpError::not_found(match shown.number {
            Some(number) => format!("{whose} no build #{number}"),
            None => format!("{whose} no build yet"),
        })
        .with_hint("See the builds with [list_builds].")),
        several => Err(ambiguous(value, several)),
    }
}

/// As [`resolve`], for what ends a build. In the folder of a repository that
/// is not an app, a bare `latest` would end a build of some other app.
pub async fn resolve_to_end(cx: &Cx<'_>, value: &Id) -> Result<String, OpError> {
    let bare = parse(value.as_str()).is_some_and(|shown| shown == NEWEST_OF_ALL);
    if let Some(repository) = cx.here
        && bare
        && app::here(cx).await?.is_none()
    {
        return Err(OpError::new(
            "app_required",
            format!("{repository}, the repository here, is not an app in Oore"),
        )
        .with_hint("Name the app, as in Kite/latest, or the build."));
    }
    resolve(cx, value).await
}

fn ambiguous(value: &str, builds: &[Build]) -> OpError {
    let app = |build: &Build| {
        let context = build.context.as_ref();
        context
            .and_then(|context| context.project_name.clone())
            .unwrap_or_else(|| build.project_id.clone())
    };
    let listed: String = builds
        .iter()
        .map(|build| format!("\n  {}#{}  {}", app(build), build.build_number, build.id))
        .collect();
    OpError::new(
        "ambiguous_name",
        format!("{} apps have a build {value}:{listed}", builds.len()),
    )
    .with_hint("Name the app too, as listed.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_go_by_the_number_people_see() {
        let shown = |app, number| Some(Shown { app, number });
        assert_eq!(parse("12"), shown(None, Some(12)));
        assert_eq!(parse("#12"), shown(None, Some(12)));
        assert_eq!(parse("Kite#12"), shown(Some("Kite"), Some(12)));
        assert_eq!(parse("Kite/12"), shown(Some("Kite"), Some(12)));
        assert_eq!(parse("Kite/#12"), shown(Some("Kite"), Some(12)));
        assert_eq!(
            parse("zerodha/kite#12"),
            shown(Some("zerodha/kite"), Some(12))
        );
        assert_eq!(parse("latest"), shown(None, None));
        assert_eq!(parse("Kite/latest"), shown(Some("Kite"), None));
        for id in [
            "58a7d3c0-29fc-4daf-99f0-ef4cacc226cf",
            "b1",
            "Kite#",
            "Kite/x",
        ] {
            assert_eq!(parse(id), None, "{id}");
        }
    }
}
