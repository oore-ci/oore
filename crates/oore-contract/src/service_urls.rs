//! Where Oore reaches Apple, Google and GitHub: always the real service,
//! unless a test names a stand-in on this machine.
//!
//! A stand-in is named by an environment variable or by [`use_stand_in`], and
//! only a plain `http://` address on loopback is accepted. So no setting can
//! send a store key or a token to another machine.

use std::sync::OnceLock;

/// An outside service whose address a test may replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// Every `*.googleapis.com` host Oore calls: Play publishing, Play
    /// reporting, Firebase, Crashlytics and the token endpoint. Their paths
    /// do not overlap, so one stand-in serves them all.
    GoogleApis,
    /// `api.appstoreconnect.apple.com`.
    AppStoreConnect,
    /// `api.github.com`.
    GitHubApi,
}

impl Service {
    /// The variable that names a stand-in for this service.
    pub const fn env(self) -> &'static str {
        match self {
            Self::GoogleApis => "OORE_STAND_IN_GOOGLE_APIS",
            Self::AppStoreConnect => "OORE_STAND_IN_APP_STORE_CONNECT",
            Self::GitHubApi => "OORE_STAND_IN_GITHUB_API",
        }
    }

    fn slot(self) -> &'static OnceLock<Option<String>> {
        static GOOGLE: OnceLock<Option<String>> = OnceLock::new();
        static APPLE: OnceLock<Option<String>> = OnceLock::new();
        static GITHUB: OnceLock<Option<String>> = OnceLock::new();
        match self {
            Self::GoogleApis => &GOOGLE,
            Self::AppStoreConnect => &APPLE,
            Self::GitHubApi => &GITHUB,
        }
    }

    /// The stand-in's origin, such as `http://127.0.0.1:4010`, if one is set.
    pub fn stand_in(self) -> Option<&'static str> {
        self.slot()
            .get_or_init(|| {
                let raw = std::env::var(self.env()).ok()?;
                let origin = loopback_origin(&raw);
                if origin.is_none() {
                    eprintln!(
                        "{} is ignored: only an http:// address on 127.0.0.1, localhost or [::1] is accepted",
                        self.env()
                    );
                }
                origin
            })
            .as_deref()
    }

    /// `real` (an origin such as `https://api.github.com`), or the stand-in.
    pub fn origin(self, real: &'static str) -> &'static str {
        self.stand_in().unwrap_or(real)
    }
}

/// Points `service` at a stand-in for the rest of this process. For tests
/// that call Oore's code directly; a spawned daemon or runner takes the
/// variable of [`Service::env`] instead. Returns whether it took effect: the
/// first address a process uses stays.
pub fn use_stand_in(service: Service, origin: &str) -> bool {
    let Some(origin) = loopback_origin(origin) else {
        return false;
    };
    service
        .slot()
        .get_or_init(|| Some(origin.clone()))
        .as_deref()
        == Some(origin.as_str())
}

/// `raw` without a trailing slash, when it is `http://<loopback>:<port>`.
fn loopback_origin(raw: &str) -> Option<String> {
    let origin = raw.trim().trim_end_matches('/');
    let authority = origin.strip_prefix("http://")?;
    let (host, port) = authority.rsplit_once(':')?;
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    (loopback && port.parse::<u16>().is_ok_and(|port| port != 0)).then(|| origin.to_string())
}

#[cfg(test)]
mod tests {
    use super::loopback_origin;

    #[test]
    fn only_loopback_http_is_a_stand_in() {
        assert_eq!(
            loopback_origin("http://127.0.0.1:4010/").as_deref(),
            Some("http://127.0.0.1:4010")
        );
        assert!(loopback_origin("http://localhost:80").is_some());
        assert!(loopback_origin("http://[::1]:9000").is_some());
        for refused in [
            "https://127.0.0.1:4010",
            "http://example.com:4010",
            "http://127.0.0.1.example.com:4010",
            "http://user@127.0.0.1:4010",
            "http://127.0.0.1:4010/path",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "",
        ] {
            assert_eq!(loopback_origin(refused), None, "{refused}");
        }
    }
}
