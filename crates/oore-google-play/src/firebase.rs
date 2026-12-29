//! Finds the Firebase apps a service account can see, so nobody has to look
//! up their IDs.

use futures_util::future::join_all;
use serde_json::Value;

use crate::PlayApiError;

/// Where the Firebase Management API answers.
fn base() -> String {
    let origin = crate::google_origin("https://firebase.googleapis.com");
    format!("{origin}/v1beta1")
}
/// The most Firebase projects looked into.
const MAX_PROJECTS: usize = 25;
/// The most pages read of one list. Google caps a page at 100 entries, so
/// this is 1,000 apps of a project.
const MAX_PAGES: usize = 10;

/// An app registered in a Firebase project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirebaseApp {
    /// `android` or `ios`.
    pub platform: String,
    pub app_id: String,
    /// The package name or bundle ID.
    pub identifier: String,
    pub name: Option<String>,
    /// The project's ID.
    pub project: String,
}

async fn get(
    http: &reqwest::Client,
    token: &str,
    path: &str,
    page_token: Option<&str>,
) -> anyhow::Result<Value> {
    let mut request = http
        .get(format!("{}/{path}", base()))
        .query(&[("pageSize", "100")])
        .bearer_auth(token);
    if let Some(page_token) = page_token {
        request = request.query(&[("pageToken", page_token)]);
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(PlayApiError {
            action: "list Firebase apps".into(),
            status,
            message: crate::google_error_message(&body),
            retry_after: None,
        }
        .into());
    }
    Ok(serde_json::from_str(&body)?)
}

/// Every page of the list at `path`, following `nextPageToken` until Google
/// sends none, `enough` says to stop, or [`MAX_PAGES`] were read.
async fn pages(
    http: &reqwest::Client,
    token: &str,
    path: &str,
    enough: impl Fn(&[Value]) -> bool,
) -> anyhow::Result<Vec<Value>> {
    let mut answers = Vec::new();
    let mut page_token: Option<String> = None;
    while answers.len() < MAX_PAGES {
        let answer = get(http, token, path, page_token.as_deref()).await?;
        page_token = answer["nextPageToken"]
            .as_str()
            .filter(|next| !next.is_empty())
            .map(str::to_string);
        answers.push(answer);
        if page_token.is_none() || enough(&answers) {
            break;
        }
    }
    Ok(answers)
}

fn apps_of(project: &str, answer: &Value) -> Vec<FirebaseApp> {
    let text = |app: &Value, field: &str| {
        app[field]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let apps = answer["apps"].as_array().map_or(&[][..], Vec::as_slice);
    apps.iter()
        .filter_map(|app| {
            let platform = match app["platform"].as_str()? {
                "ANDROID" => "android",
                "IOS" => "ios",
                _ => return None,
            };
            Some(FirebaseApp {
                platform: platform.to_string(),
                app_id: text(app, "appId")?,
                identifier: text(app, "namespace").unwrap_or_default(),
                name: text(app, "displayName"),
                project: project.to_string(),
            })
        })
        .collect()
}

/// The Android and iOS apps of every Firebase project the account can see.
/// A project that does not answer is left out while another does.
pub async fn list_apps(http: &reqwest::Client, token: &str) -> anyhow::Result<Vec<FirebaseApp>> {
    let listed = |pages: &[Value]| -> usize {
        pages
            .iter()
            .filter_map(|page| page["results"].as_array())
            .map(Vec::len)
            .sum()
    };
    let projects = pages(http, token, "projects", |read| listed(read) >= MAX_PROJECTS).await?;
    let ids = projects
        .iter()
        .filter_map(|page| page["results"].as_array())
        .flatten()
        .filter_map(|project| project["projectId"].as_str())
        .take(MAX_PROJECTS);
    let answers = join_all(ids.map(|id| async move {
        let path = format!("projects/{id}:searchApps");
        pages(http, token, &path, |_| false).await.map(|read| {
            read.iter()
                .flat_map(|answer| apps_of(id, answer))
                .collect::<Vec<_>>()
        })
    }))
    .await;
    let mut apps = Vec::new();
    let mut refused = None;
    for answer in answers {
        match answer {
            Ok(found) => apps.extend(found),
            Err(error) => refused = Some(error),
        }
    }
    match refused {
        Some(error) if apps.is_empty() => Err(error),
        _ => Ok(apps),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_apps_are_left_out() {
        let answer = serde_json::json!({ "apps": [
            { "platform": "ANDROID", "appId": "1:42:android:ab", "namespace": "com.shop", "displayName": "Shop" },
            { "platform": "IOS", "appId": "1:42:ios:cd", "namespace": "com.shop.ios" },
            { "platform": "WEB", "appId": "1:42:web:ef", "namespace": "x" },
        ]});
        let apps = apps_of("shop-prod", &answer);
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].name.as_deref(), Some("Shop"));
        assert_eq!(apps[1].platform, "ios");
        assert_eq!(apps[1].identifier, "com.shop.ios");
    }
}
