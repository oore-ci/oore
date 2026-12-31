//! Turns a store's refusal into one line people can act on, with who was
//! refused and where to fix it. The store's own words stay as the detail.

use oore_contract::{StoreProblem, StoreProblemCode as Code, StoreReadStatus};
use oore_google_play::crashlytics::CrashlyticsError;
use oore_google_play::{InvalidKey, PlayApiError, TokenRefused};
use reqwest::StatusCode;

use crate::app_store_connect::AscError;

const PLAY_USERS: &str = "https://play.google.com/console/developers/users-and-permissions";
const APPLE_KEYS: &str = "https://appstoreconnect.apple.com/access/integrations/api";

/// Nothing to read the store with.
#[derive(Debug)]
pub(crate) struct NotConnected(pub String);

/// Not asked yet: the store wants fewer calls, or an upload is under way.
/// Nothing is wrong with the account.
#[derive(Debug)]
pub(crate) struct Postponed(pub String);

macro_rules! plain_error {
    ($($name:ident),*) => {$(
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl std::error::Error for $name {}
    )*};
}
plain_error!(NotConnected, Postponed);

fn problem(code: Code, message: impl Into<String>) -> StoreProblem {
    StoreProblem {
        code,
        message: message.into(),
        detail: None,
        account: None,
        fix_url: None,
    }
}

fn retried(store: &str) -> StoreProblem {
    problem(
        Code::Unavailable,
        format!("{store} did not answer. Oore tries again soon"),
    )
}

/// The page Google links to for switching an API on.
fn google_link(message: &str) -> Option<String> {
    let start = message.find("https://console.")?;
    let link = message[start..].split_whitespace().next()?;
    Some(link.trim_end_matches(['.', ',']).to_string())
}

fn api_off(message: &str) -> bool {
    message.contains("has not been used") || message.contains("SERVICE_DISABLED")
}

fn play_answer(error: &PlayApiError) -> StoreProblem {
    match error.status {
        StatusCode::FORBIDDEN if api_off(&error.message) => StoreProblem {
            fix_url: google_link(&error.message),
            ..problem(
                Code::ApiOff,
                "The Google Play API is off in this account's Google Cloud project",
            )
        },
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => StoreProblem {
            fix_url: Some(PLAY_USERS.to_string()),
            ..problem(
                Code::NoAccess,
                "This account has no access to the app in Google Play",
            )
        },
        StatusCode::NOT_FOUND => problem(
            Code::AppNotFound,
            "Google Play has no app with this package name",
        ),
        status if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() => {
            retried("Google Play")
        }
        _ => problem(Code::Other, "Google Play refused the request"),
    }
}

fn apple_answer(error: &AscError) -> StoreProblem {
    let answered = |status: &str| error.0.contains(&format!(" failed ({status}"));
    let fix_url = Some(APPLE_KEYS.to_string());
    let clock = error
        .0
        .lines()
        .find(|line| line.starts_with(crate::apple_api::CLOCK_IS_OFF));
    if answered("401")
        && let Some(clock) = clock
    {
        // The key is fine, and a new one would be refused as well.
        problem(Code::Other, clock)
    } else if answered("401") {
        StoreProblem {
            fix_url,
            ..problem(Code::KeyInvalid, "Apple did not accept this key")
        }
    } else if answered("403") {
        StoreProblem {
            fix_url,
            ..problem(
                Code::NoAccess,
                "This key has no access to the app in App Store Connect",
            )
        }
    } else if error.is_rate_limited() || !error.is_refusal() {
        retried("App Store Connect")
    } else {
        problem(Code::Other, "App Store Connect refused the request")
    }
}

/// Why a store could not be read. `store` is its name for people and
/// `account` who asked.
pub(crate) fn explain(store: &str, account: Option<String>, error: &anyhow::Error) -> StoreProblem {
    let found = if let Some(NotConnected(_)) = error.downcast_ref() {
        problem(Code::NotConnected, format!("{store} is not connected"))
    } else if let Some(Postponed(_)) = error.downcast_ref() {
        problem(
            Code::Unavailable,
            format!("{store} asked Oore to wait. It tries again soon"),
        )
    } else if let Some(answer) = error.downcast_ref::<PlayApiError>() {
        play_answer(answer)
    } else if let Some(answer) = error.downcast_ref::<AscError>() {
        apple_answer(answer)
    } else if error.downcast_ref::<InvalidKey>().is_some() {
        problem(Code::KeyInvalid, "This is not a Google service account key")
    } else if let Some(refused) = error.downcast_ref::<TokenRefused>() {
        if refused.status.is_server_error() || refused.status == StatusCode::TOO_MANY_REQUESTS {
            retried("Google")
        } else {
            problem(Code::KeyInvalid, "Google did not accept this account's key")
        }
    } else if error.chain().any(|cause| cause.is::<reqwest::Error>()) {
        retried(store)
    } else {
        problem(Code::Other, format!("{store} could not be read"))
    };
    StoreProblem {
        account,
        detail: Some(format!("{error:#}")),
        ..found
    }
}

/// The same for the monthly reports of a Google Play account.
pub(crate) fn explain_reports(account: Option<String>, error: &anyhow::Error) -> StoreProblem {
    let general = explain("Google Play", account, error);
    let Some(refused) = error.downcast_ref::<PlayApiError>() else {
        return general;
    };
    let found = match refused.status {
        StatusCode::FORBIDDEN => StoreProblem {
            fix_url: Some(PLAY_USERS.to_string()),
            ..problem(
                Code::NoAccess,
                "This account may not download bulk reports in Google Play",
            )
        },
        StatusCode::NOT_FOUND => problem(
            Code::AppNotFound,
            "This reports bucket has no install report for the app",
        ),
        _ => return general,
    };
    // The error's own text gives advice about releases.
    StoreProblem {
        account: general.account,
        detail: Some(refused.message.clone()),
        ..found
    }
}

/// The same for a Firebase app, `1:<project number>:<platform>:<hash>`.
pub(crate) fn explain_crashlytics(
    app_id: &str,
    account: Option<String>,
    error: &CrashlyticsError,
) -> StoreProblem {
    let project = app_id.split(':').nth(1).unwrap_or_default();
    let console = |page: &str| {
        Some(format!(
            "https://console.cloud.google.com/{page}?project={project}"
        ))
    };
    let found = match error {
        CrashlyticsError::ApiOff { project } => StoreProblem {
            fix_url: Some(format!(
                "https://console.cloud.google.com/apis/library/firebasecrashlytics.googleapis.com?project={project}"
            )),
            ..problem(
                Code::ApiOff,
                "The Crashlytics API is off in this account's Google Cloud project",
            )
        },
        CrashlyticsError::NotAllowed(_) => StoreProblem {
            fix_url: console("iam-admin/iam"),
            ..problem(
                Code::NoAccess,
                "This account needs the Firebase Crashlytics Viewer role in this Firebase project",
            )
        },
        CrashlyticsError::NoSuchApp | CrashlyticsError::InvalidAppId => {
            problem(Code::AppNotFound, "Firebase has no app with this ID")
        }
        CrashlyticsError::SignInRefused(_) | CrashlyticsError::Refused(_) => {
            problem(Code::Other, "Crashlytics refused the request")
        }
        CrashlyticsError::Unavailable(_) => retried("Crashlytics"),
    };
    StoreProblem {
        account,
        detail: Some(error.to_string()),
        ..found
    }
}

/// A read's state as kept in a row, for the app. An old problem is not shown
/// while a new read is under way: it may be over.
pub(crate) fn status(
    reading: bool,
    checked_at: Option<i64>,
    problem: Option<&str>,
) -> StoreReadStatus {
    StoreReadStatus {
        reading,
        checked_at,
        problem: problem
            .filter(|_| !reading)
            .and_then(|raw| serde_json::from_str(raw).ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn play(status: u16, message: &str) -> StoreProblem {
        let error = anyhow::Error::new(PlayApiError {
            action: "read".into(),
            status: StatusCode::from_u16(status).unwrap(),
            message: message.into(),
            retry_after: None,
        });
        explain("Google Play", Some("ci@acme.com".into()), &error)
    }

    #[test]
    fn a_refusal_says_who_and_where() {
        let refused = play(403, "The caller does not have permission");
        assert_eq!(refused.code, Code::NoAccess);
        assert_eq!(refused.account.as_deref(), Some("ci@acme.com"));
        assert_eq!(refused.fix_url.as_deref(), Some(PLAY_USERS));
        assert!(refused.message.len() < 80);
        assert!(refused.detail.unwrap().contains("The caller does not"));

        let off = play(
            403,
            "API has not been used in project 1 before. Enable it by visiting \
             https://console.developers.google.com/apis/api/x/overview?project=1 then retry.",
        );
        assert_eq!(off.code, Code::ApiOff);
        assert_eq!(
            off.fix_url.as_deref(),
            Some("https://console.developers.google.com/apis/api/x/overview?project=1")
        );
        assert_eq!(play(503, "busy").code, Code::Unavailable);
        for (status, code) in [
            (StatusCode::BAD_REQUEST, Code::KeyInvalid),
            (StatusCode::TOO_MANY_REQUESTS, Code::Unavailable),
            (StatusCode::BAD_GATEWAY, Code::Unavailable),
        ] {
            let message = "no token".into();
            let refused = anyhow::Error::new(TokenRefused { status, message });
            assert_eq!(explain("Google Play", None, &refused).code, code);
        }

        let role = explain_crashlytics(
            "1:42:ios:ab",
            None,
            &CrashlyticsError::NotAllowed("no".into()),
        );
        assert_eq!(
            role.fix_url.as_deref(),
            Some("https://console.cloud.google.com/iam-admin/iam?project=42")
        );
    }

    #[test]
    fn apple_answers_are_told_apart() {
        let code = |text: &str, refused| {
            explain(
                "App Store",
                None,
                &anyhow::Error::new(AscError(text.into(), refused)),
            )
            .code
        };
        assert_eq!(
            code(
                "Reading failed (401 Unauthorized): x\nThis server's clock is 10 minutes ahead, so",
                true
            ),
            Code::Other
        );
        assert_eq!(
            code("Reading failed (401 Unauthorized): x", true),
            Code::KeyInvalid
        );
        assert_eq!(
            code("Reading failed (403 Forbidden): x", true),
            Code::NoAccess
        );
        assert_eq!(
            code("Reading failed (429 Too Many Requests): x", true),
            Code::Unavailable
        );
        assert_eq!(code("timed out", false), Code::Unavailable);
    }

    #[test]
    fn an_old_problem_is_not_shown_during_a_new_read() {
        let raw = serde_json::to_string(&play(403, "no")).unwrap();
        assert!(status(true, Some(1), Some(&raw)).problem.is_none());
        assert!(status(false, Some(1), Some(&raw)).problem.is_some());
    }
}
