//! What the stand-in keeps: resources in Apple's JSON:API shape, and how one
//! kind reaches another.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

/// One resource. `attrs` may hold keys that start with `_`: the stand-in's
/// own notes, which are never sent.
#[derive(Debug, Clone, Default)]
pub struct Res {
    pub id: String,
    pub attrs: Map<String, Value>,
    /// To-one relationships the resource itself holds.
    pub one: BTreeMap<String, String>,
    /// To-many relationships the resource itself holds.
    pub many: BTreeMap<String, Vec<String>>,
}

impl Res {
    pub fn str(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).and_then(Value::as_str)
    }

    pub fn text(&self, name: &str) -> String {
        self.str(name).unwrap_or_default().to_string()
    }

    pub fn bool(&self, name: &str) -> Option<bool> {
        self.attrs.get(name).and_then(Value::as_bool)
    }

    pub fn int(&self, name: &str) -> i64 {
        self.attrs.get(name).and_then(Value::as_i64).unwrap_or(0)
    }

    pub fn set(&mut self, name: &str, value: impl Into<Value>) {
        self.attrs.insert(name.to_string(), value.into());
    }

    pub fn is(&self, name: &str, value: &str) -> bool {
        self.str(name) == Some(value)
    }

    pub fn one(&self, name: &str) -> Option<&str> {
        self.one.get(name).map(String::as_str)
    }

    pub fn many(&self, name: &str) -> &[String] {
        self.many.get(name).map_or(&[], Vec::as_slice)
    }

    /// Whether a blank or missing text attribute.
    pub fn blank(&self, name: &str) -> bool {
        self.str(name).is_none_or(|text| text.trim().is_empty())
    }
}

/// How a relationship is kept.
#[derive(Debug, Clone, Copy)]
pub enum Link {
    /// In the resource's own `one`.
    One,
    /// In the resource's own `many`.
    Many,
    /// The other kind points here through its to-one `via`.
    Back { via: &'static str, many: bool },
    /// The other kind lists this resource in its to-many `via`.
    BackMany { via: &'static str },
}

/// The kind a relationship leads to and how it is kept, for every
/// relationship the stand-in models. The ones Apple's schema does not show
/// (a phased release's version, say) are used inside and never sent.
pub fn link(kind: &str, name: &str) -> Option<(&'static str, Link)> {
    use Link::{Back, BackMany, Many, One};
    let back = |via| Back { via, many: true };
    let back_one = |via| Back { via, many: false };
    Some(match (kind, name) {
        ("apps", "appStoreVersions") => ("appStoreVersions", back("app")),
        ("apps", "builds") => ("builds", back("app")),
        ("apps", "preReleaseVersions") => ("preReleaseVersions", back("app")),
        ("apps", "betaGroups") => ("betaGroups", back("app")),
        ("apps", "appInfos") => ("appInfos", back("app")),
        ("apps", "reviewSubmissions") => ("reviewSubmissions", back("app")),
        ("builds", "app") => ("apps", One),
        ("builds", "preReleaseVersion") => ("preReleaseVersions", One),
        ("builds", "appStoreVersion") => ("appStoreVersions", back_one("build")),
        ("builds", "betaGroups") => ("betaGroups", Many),
        ("builds", "individualTesters") => ("betaTesters", Many),
        ("builds", "betaBuildLocalizations") => ("betaBuildLocalizations", back("build")),
        ("builds", "buildBetaDetail") => ("buildBetaDetails", back_one("build")),
        ("builds", "betaAppReviewSubmission") => ("betaAppReviewSubmissions", back_one("build")),
        ("preReleaseVersions", "app") => ("apps", One),
        ("preReleaseVersions", "builds") => ("builds", back("preReleaseVersion")),
        ("appStoreVersions", "app") => ("apps", One),
        ("appStoreVersions", "build") => ("builds", One),
        ("appStoreVersions", "appStoreVersionLocalizations") => {
            ("appStoreVersionLocalizations", back("appStoreVersion"))
        }
        ("appStoreVersions", "appStoreVersionPhasedRelease") => {
            ("appStoreVersionPhasedReleases", back_one("appStoreVersion"))
        }
        ("appStoreVersions", "appStoreReviewDetail") => {
            ("appStoreReviewDetails", back_one("appStoreVersion"))
        }
        ("appStoreVersionLocalizations", "appStoreVersion") => ("appStoreVersions", One),
        ("appStoreVersionLocalizations", "appScreenshotSets") => {
            ("appScreenshotSets", back("appStoreVersionLocalization"))
        }
        ("appScreenshotSets", "appStoreVersionLocalization") => {
            ("appStoreVersionLocalizations", One)
        }
        ("appScreenshotSets", "appScreenshots") => ("appScreenshots", back("appScreenshotSet")),
        ("appScreenshots", "appScreenshotSet") => ("appScreenshotSets", One),
        ("appStoreReviewDetails", "appStoreVersion") => ("appStoreVersions", One),
        ("appStoreVersionPhasedReleases", "appStoreVersion") => ("appStoreVersions", One),
        ("reviewSubmissions", "app") => ("apps", One),
        ("reviewSubmissions", "items") => ("reviewSubmissionItems", back("reviewSubmission")),
        ("reviewSubmissions", "appStoreVersionForReview") => ("appStoreVersions", One),
        ("reviewSubmissionItems", "appStoreVersion") => ("appStoreVersions", One),
        ("reviewSubmissionItems", "reviewSubmission") => ("reviewSubmissions", One),
        ("appInfos", "app") => ("apps", One),
        ("appInfos", "ageRatingDeclaration") => ("ageRatingDeclarations", back_one("appInfo")),
        ("ageRatingDeclarations", "appInfo") => ("appInfos", One),
        ("betaGroups", "app") => ("apps", One),
        ("betaGroups", "builds") => ("builds", BackMany { via: "betaGroups" }),
        ("betaGroups", "betaTesters") => ("betaTesters", Many),
        ("betaTesters", "betaGroups") => ("betaGroups", BackMany { via: "betaTesters" }),
        ("betaTesters", "builds") => (
            "builds",
            BackMany {
                via: "individualTesters",
            },
        ),
        ("betaTesters", "apps") => ("apps", Many),
        ("betaBuildLocalizations", "build") => ("builds", One),
        ("betaAppReviewSubmissions", "build") => ("builds", One),
        ("buildBetaDetails", "build") => ("builds", One),
        ("profiles", "bundleId") => ("bundleIds", One),
        ("profiles", "certificates") => ("certificates", Many),
        ("profiles", "devices") => ("devices", Many),
        ("bundleIds", "profiles") => ("profiles", back("bundleId")),
        ("bundleIds", "bundleIdCapabilities") => ("bundleIdCapabilities", back("bundleId")),
        ("bundleIdCapabilities", "bundleId") => ("bundleIds", One),
        ("users", "visibleApps") => ("apps", Many),
        _ => return None,
    })
}

/// What a relationship of one resource leads to.
#[derive(Debug, Clone)]
pub enum Related {
    One(&'static str, Option<String>),
    Many(&'static str, Vec<String>),
}

/// Every resource, by kind, in the order it was made.
#[derive(Default)]
pub struct Db {
    kinds: HashMap<String, Vec<Res>>,
    made: u64,
}

impl Db {
    fn next(&mut self) -> u64 {
        self.made += 1;
        self.made
    }

    /// A UUID-shaped id, as builds and versions have. The middle spells
    /// "WAND" in hex so no one takes it for Apple's.
    pub fn uuid(&mut self) -> String {
        format!("{:08x}-5741-4e44-8000-000000000000", self.next())
    }

    /// A ten-digit id, as apps have.
    pub fn numeric(&mut self) -> String {
        (6_470_000_000 + self.next()).to_string()
    }

    /// A ten-character id, as certificates, profiles and devices have.
    pub fn short(&mut self) -> String {
        format!("SI{:08}", self.next())
    }

    pub fn all(&self, kind: &str) -> &[Res] {
        self.kinds.get(kind).map_or(&[], Vec::as_slice)
    }

    pub fn get(&self, kind: &str, id: &str) -> Option<&Res> {
        self.all(kind).iter().find(|res| res.id == id)
    }

    pub fn get_mut(&mut self, kind: &str, id: &str) -> Option<&mut Res> {
        self.kinds
            .get_mut(kind)?
            .iter_mut()
            .find(|res| res.id == id)
    }

    pub fn each_mut(&mut self, kind: &str) -> impl Iterator<Item = &mut Res> {
        self.kinds.get_mut(kind).into_iter().flatten()
    }

    pub fn insert(&mut self, kind: &str, res: Res) -> String {
        let id = res.id.clone();
        self.kinds.entry(kind.to_string()).or_default().push(res);
        id
    }

    pub fn remove(&mut self, kind: &str, id: &str) -> Option<Res> {
        let all = self.kinds.get_mut(kind)?;
        let at = all.iter().position(|res| res.id == id)?;
        Some(all.remove(at))
    }

    pub fn find(&self, kind: &str, wanted: impl Fn(&Res) -> bool) -> Option<&Res> {
        self.all(kind).iter().find(|res| wanted(res))
    }

    pub fn ids(&self, kind: &str, wanted: impl Fn(&Res) -> bool) -> Vec<String> {
        self.all(kind)
            .iter()
            .filter(|res| wanted(res))
            .map(|res| res.id.clone())
            .collect()
    }

    /// The first resource of `kind` whose to-one `via` is `id`.
    pub fn pointing(&self, kind: &str, via: &str, id: &str) -> Option<&Res> {
        self.find(kind, |res| res.one(via) == Some(id))
    }

    pub fn related(&self, kind: &str, res: &Res, name: &str) -> Option<Related> {
        let (target, how) = link(kind, name)?;
        Some(match how {
            Link::One => Related::One(target, res.one(name).map(str::to_string)),
            Link::Many => Related::Many(target, res.many(name).to_vec()),
            Link::Back { via, many } => {
                let ids = self.ids(target, |other| other.one(via) == Some(res.id.as_str()));
                if many {
                    Related::Many(target, ids)
                } else {
                    Related::One(target, ids.into_iter().next())
                }
            }
            Link::BackMany { via } => Related::Many(
                target,
                self.ids(target, |other| other.many(via).contains(&res.id)),
            ),
        })
    }
}

/// A new resource with these attributes.
pub fn res(id: String, attrs: Value) -> Res {
    Res {
        id,
        attrs: attrs.as_object().cloned().unwrap_or_default(),
        ..Res::default()
    }
}

/// Seconds since 1970 as Apple writes a date.
pub fn date(at: i64) -> Value {
    json!(
        chrono::DateTime::from_timestamp(at, 0)
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    )
}

/// A date Apple or a caller wrote, as seconds since 1970.
pub fn seconds(date: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|date| date.timestamp())
}

/// The whole numbers of a dotted version, or `None` if it is not one to
/// three of them.
pub fn dotted(version: &str) -> Option<Vec<u64>> {
    let parts: Vec<&str> = version.split('.').collect();
    if !(1..=3).contains(&parts.len()) {
        return None;
    }
    parts
        .iter()
        .map(|part| {
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        })
        .collect()
}

/// Compares version or build numbers part by part as whole numbers, a
/// missing part counting as zero, as in Apple's Technical Note TN2420.
pub fn compare_dotted(a: &str, b: &str) -> Ordering {
    let numbers = |text: &str| -> Vec<u64> {
        text.split('.')
            .map(|part| part.trim().parse().unwrap_or(0))
            .collect()
    };
    let (a, b) = (numbers(a), numbers(b));
    (0..a.len().max(b.len()))
        .map(|at| {
            a.get(at)
                .copied()
                .unwrap_or(0)
                .cmp(&b.get(at).copied().unwrap_or(0))
        })
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}
