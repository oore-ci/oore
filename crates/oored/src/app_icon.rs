//! Picks an app's own icon out of the files of its repository.
//!
//! Only the names decide here; `project_logos` reads the files. A candidate is
//! an iOS or macOS icon set, an Android launcher icon or a web app icon. The
//! main app of a repository beats a nested or example one, a store flavor
//! beats a development one, and an icon Flutter put there is no icon at all.

use std::collections::BTreeMap;

use serde::Deserialize;

/// A file of the repository, with the id Git gives its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepositoryFile {
    pub path: String,
    pub blob: String,
}

/// Where an icon may be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IconCandidate {
    /// An Xcode icon set: its `Contents.json` says which image is which.
    Set {
        contents: Option<String>,
        images: Vec<String>,
    },
    File(String),
}

/// Icons `flutter create` writes, by Git blob id. An app that still has them
/// never got an icon, and every such app would look the same.
const TEMPLATE_ICONS: [&str; 17] = [
    // ios: Icon-App-1024x1024@1x, 60x60@3x, 60x60@2x (also 40x40@3x), 83.5x83.5@2x, 76x76@2x
    "dc9ada4725e9b0ddb1deab583e5b5102493aa332",
    "e9f5fea27c705180eb716271f41b582e76dcbd90",
    "0ec303439225b78712f49115768196d8d76f6790",
    "0467bf12aa4d28f374bb26596605a46dcbb3e7c8",
    "8953cba09064923c5daf2d37e7c3c836ccdd794b",
    // macos: app_icon_1024 (two generations), 512, 256
    "82b6f9d9a33e198f5747104729e1fcef999772a5",
    "3c4935a7ca84f0976aca34b7f2895d65fb94d1ea",
    "326c0e72c9d820600887813b3b98d0dd69c5d4e8",
    "bdb57226d5f2bd20f11934f4903f16459cf52379",
    // android: ic_launcher in xxxhdpi, xxhdpi, xhdpi, hdpi, mdpi
    "4d6372eebdb28e45604e46eeda8dd24651419bc0",
    "d5f1c8d34e7a88e3f88bea192c3a370d44689c3c",
    "09d4391482be68e9e4a07fab769b5de337d16eb1",
    "db77bb4b7b0906d62b1847e87f15cdcacf6a4f29",
    "17987b79bb8a35cc66c3c1fd44f5a5526c1b78be",
    // web: Icon-512, Icon-192, Icon-maskable-512
    "88cfd48dff1169879ba46840804b412fe02fefd6",
    "b749bfef07473333cf1dd31e9eed89862a5d52aa",
    "d69c56691fbdb0b7efa65097c7cc1edac12a6d3e",
];

/// Folders that hold other people's code or build output.
const NOT_THE_APP: [&str; 9] = [
    "node_modules",
    "pods",
    "carthage",
    "build",
    "vendor",
    "third_party",
    ".symlinks",
    ".dart_tool",
    "deriveddata",
];

/// Words in a folder's name that say it is beside the main app.
const BESIDE_THE_APP: [&str; 12] = [
    "example",
    "sample",
    "demo",
    "test",
    "fixture",
    "playground",
    "watch",
    "widget",
    "extension",
    "clip",
    "wear",
    "template",
];

const DEVELOPMENT_FLAVORS: [&str; 10] = [
    "dev", "stag", "beta", "alpha", "qa", "uat", "debug", "test", "nightly", "internal",
];

const LAUNCHER_NAMES: [&str; 3] = ["ic_launcher", "launcher_icon", "app_icon"];

fn is_image(name: &str) -> bool {
    [".png", ".webp", ".jpg", ".jpeg"]
        .iter()
        .any(|end| name.ends_with(end))
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// Letters and digits only, so `flutter-shop` is `FlutterShop`.
fn plain(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// 0 for the main flavor, 1 for a store one, 2 for an unknown one, 3 for one
/// people build for themselves.
fn flavor_rank(name: &str, main: &str) -> u8 {
    let name = name.to_ascii_lowercase();
    if name == main {
        return 0;
    }
    let rest = name.strip_prefix(main).unwrap_or(&name);
    if DEVELOPMENT_FLAVORS.iter().any(|word| rest.contains(word)) {
        3
    } else if ["prod", "release", "live", "store"]
        .iter()
        .any(|word| rest.contains(word))
    {
        1
    } else {
        2
    }
}

/// Lower is better, field by field.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    beside: bool,
    other_name: bool,
    depth: usize,
    development: bool,
    platform: u8,
    flavor: u8,
    density: u8,
    path: String,
}

struct Found {
    /// The app's folder in the repository.
    root: Vec<String>,
    platform: u8,
    flavor: u8,
    density: u8,
}

/// What an icon set or launcher icon at `path` stands for, or `None` when the
/// file is not an icon. `folders` is `path` without its last part.
fn classify(folders: &[&str], name: &str) -> Option<Found> {
    let lower = name.to_ascii_lowercase();
    let before = |marker: &str| {
        folders
            .iter()
            .position(|folder| folder.eq_ignore_ascii_case(marker))
            .map(|at| folders[..at].iter().map(ToString::to_string).collect())
    };
    if let Some(set) = folders
        .last()
        .and_then(|folder| folder.strip_suffix(".appiconset"))
    {
        let mac = before("macos");
        let platform = if mac.is_some() { 3 } else { 0 };
        let catalog = folders
            .iter()
            .position(|folder| folder.ends_with(".xcassets"))
            .unwrap_or(folders.len() - 1);
        let root = mac.or_else(|| before("ios")).unwrap_or_else(|| {
            folders[..catalog.saturating_sub(1)]
                .iter()
                .map(ToString::to_string)
                .collect()
        });
        return Some(Found {
            root,
            platform,
            flavor: flavor_rank(set, "appicon"),
            density: 0,
        });
    }
    if !is_image(&lower) {
        return None;
    }
    let source_set = folders
        .iter()
        .rposition(|folder| *folder == "src")
        .and_then(|at| folders.get(at + 1).map(|set| (at, *set)));
    if let Some((at, set)) = source_set {
        let root = before("android")
            .unwrap_or_else(|| folders[..at].iter().map(ToString::to_string).collect());
        let flavor = flavor_rank(set, "main");
        if stem(&lower) == "ic_launcher-playstore" {
            return Some(Found {
                root,
                platform: 1,
                flavor,
                density: 0,
            });
        }
        let folder = folders.last()?;
        if LAUNCHER_NAMES.contains(&stem(&lower))
            && (folder.starts_with("mipmap") || folder.starts_with("drawable"))
        {
            let density = ["xxxhdpi", "xxhdpi", "xhdpi", "hdpi"]
                .iter()
                .position(|density| folder.ends_with(&format!("-{density}")))
                .map_or(4, |at| at as u8);
            return Some(Found {
                root,
                platform: 2,
                flavor,
                density,
            });
        }
    }
    if folders.ends_with(&["web", "icons"]) {
        let density = match stem(&lower) {
            "icon-512" => 0,
            "icon-192" => 1,
            _ => return None,
        };
        return Some(Found {
            root: folders[..folders.len() - 2]
                .iter()
                .map(ToString::to_string)
                .collect(),
            platform: 4,
            flavor: 0,
            density,
        });
    }
    None
}

/// The places an app's icon may be, best first. `app_name` picks between the
/// apps of one repository.
pub(crate) fn candidates(files: &[RepositoryFile], app_name: &str) -> Vec<IconCandidate> {
    let app_name = plain(app_name);
    let mut ranked: BTreeMap<Rank, IconCandidate> = BTreeMap::new();
    let mut sets: BTreeMap<String, (Rank, Option<String>, Vec<String>)> = BTreeMap::new();
    for file in files {
        let mut folders = file.path.split('/').collect::<Vec<_>>();
        let Some(name) = folders.pop() else { continue };
        let Some(found) = classify(&folders, name) else {
            continue;
        };
        let lower = folders
            .iter()
            .map(|folder| folder.to_ascii_lowercase())
            .collect::<Vec<_>>();
        if lower
            .iter()
            .any(|folder| NOT_THE_APP.contains(&folder.as_str()))
        {
            continue;
        }
        let set = name == "Contents.json" || folders.last().unwrap().ends_with(".appiconset");
        let in_set = set.then(|| folders.join("/"));
        let rank = Rank {
            // The set's own name says its flavor, not where the app is.
            beside: lower[..lower.len() - 1]
                .iter()
                .any(|folder| BESIDE_THE_APP.iter().any(|word| folder.contains(word)))
                && !found.root.iter().any(|folder| plain(folder) == app_name),
            other_name: !found.root.iter().any(|folder| {
                let folder = plain(folder);
                folder.len() > 2 && (app_name.contains(&folder) || folder.contains(&app_name))
            }),
            depth: found.root.len(),
            development: found.flavor == 3,
            platform: found.platform,
            flavor: found.flavor,
            density: found.density,
            path: in_set.clone().unwrap_or_else(|| file.path.clone()),
        };
        let template = TEMPLATE_ICONS.contains(&file.blob.as_str());
        match in_set {
            Some(set) => {
                let entry = sets.entry(set).or_insert((rank, None, Vec::new()));
                if name == "Contents.json" {
                    entry.1 = Some(file.path.clone());
                } else if is_image(&name.to_ascii_lowercase()) && !template {
                    entry.2.push(file.path.clone());
                }
            }
            None if template => {}
            None => {
                ranked.insert(rank, IconCandidate::File(file.path.clone()));
            }
        }
    }
    for (rank, contents, images) in sets.into_values() {
        if !images.is_empty() {
            ranked.insert(rank, IconCandidate::Set { contents, images });
        }
    }
    ranked.into_values().collect()
}

/// The largest side in a name such as `Icon-App-60x60@3x.png` or
/// `app_icon_512.png`.
fn side_in_name(path: &str) -> u32 {
    let name = path.rsplit('/').next().unwrap_or(path);
    let name = stem(name);
    let (name, scale) = match name.rsplit_once('@') {
        Some((rest, scale)) => (rest, scale.trim_end_matches('x').parse().unwrap_or(1)),
        None => (name, 1),
    };
    let side = name
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|digits| digits.parse::<u32>().ok())
        .filter(|side| *side <= 2048)
        .max()
        .unwrap_or(0);
    side * scale
}

/// The image of an icon set to show: the largest one for a light screen.
/// Without a readable `Contents.json` the names decide.
pub(crate) fn image_in_set(contents: Option<&str>, images: &[String]) -> Option<String> {
    #[derive(Deserialize)]
    struct Contents {
        #[serde(default)]
        images: Vec<Image>,
    }
    #[derive(Deserialize)]
    struct Image {
        filename: Option<String>,
        size: Option<String>,
        scale: Option<String>,
        #[serde(default)]
        appearances: Vec<serde_json::Value>,
    }
    let listed = contents
        .and_then(|raw| serde_json::from_str::<Contents>(raw).ok())
        .map(|contents| contents.images)
        .unwrap_or_default();
    let named = listed
        .into_iter()
        .filter(|image| image.appearances.is_empty())
        .filter_map(|image| {
            let filename = image.filename?;
            let path = images
                .iter()
                .find(|path| path.rsplit('/').next() == Some(filename.as_str()))?;
            let points: f32 = image
                .size
                .as_deref()
                .and_then(|size| size.split('x').next())
                .and_then(|side| side.parse().ok())
                .unwrap_or(0.0);
            let scale: f32 = image
                .scale
                .as_deref()
                .and_then(|scale| scale.trim_end_matches('x').parse().ok())
                .unwrap_or(1.0);
            Some(((points * scale) as u32, path.clone()))
        })
        .max();
    if let Some((_, path)) = named {
        return Some(path);
    }
    images
        .iter()
        .min_by_key(|path| {
            let name = path.to_ascii_lowercase();
            let other = ["dark", "tinted", "mono"]
                .iter()
                .any(|word| name.contains(word));
            (other, std::cmp::Reverse(side_in_name(path)), *path)
        })
        .cloned()
}

/// Whether a changed file may change an app's icon.
pub(crate) fn is_icon_path(path: &str) -> bool {
    let mut folders = path.split('/').collect::<Vec<_>>();
    folders
        .pop()
        .is_some_and(|name| classify(&folders, name).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Vec<RepositoryFile> {
        paths
            .iter()
            .map(|path| RepositoryFile {
                path: path.to_string(),
                blob: format!("blob of {path}"),
            })
            .collect()
    }

    /// The folder or file the best candidate is at.
    fn best(files: &[RepositoryFile], app: &str) -> Option<String> {
        candidates(files, app)
            .into_iter()
            .next()
            .map(|found| match found {
                IconCandidate::File(path) => path,
                IconCandidate::Set { images, .. } => {
                    images[0].rsplit_once('/').unwrap().0.to_string()
                }
            })
    }

    const IOS: &str = "ios/Runner/Assets.xcassets/AppIcon.appiconset";

    #[test]
    fn a_flutter_app_gives_its_ios_icon_first() {
        let found = files(&[
            "android/app/src/main/res/mipmap-xxxhdpi/ic_launcher.png",
            &format!("{IOS}/Contents.json"),
            &format!("{IOS}/Icon-App-1024x1024@1x.png"),
            "macos/Runner/Assets.xcassets/AppIcon.appiconset/app_icon_1024.png",
            "web/icons/Icon-512.png",
            "lib/main.dart",
        ]);
        assert_eq!(best(&found, "Shop").as_deref(), Some(IOS));
        assert_eq!(candidates(&found, "Shop").len(), 4);
    }

    #[test]
    fn an_icon_flutter_put_there_does_not_count() {
        let mut found = files(&[
            &format!("{IOS}/Contents.json"),
            &format!("{IOS}/Icon-App-1024x1024@1x.png"),
            "android/app/src/main/res/mipmap-xxxhdpi/ic_launcher.png",
        ]);
        found[1].blob = "dc9ada4725e9b0ddb1deab583e5b5102493aa332".into();
        assert_eq!(
            best(&found, "Shop").as_deref(),
            Some("android/app/src/main/res/mipmap-xxxhdpi/ic_launcher.png")
        );
        found[2].blob = "4d6372eebdb28e45604e46eeda8dd24651419bc0".into();
        assert!(candidates(&found, "Shop").is_empty());
    }

    #[test]
    fn the_store_flavor_beats_a_development_one() {
        let found = files(&[
            "ios/Runner/Assets.xcassets/AppIcon-dev.appiconset/1024.png",
            "ios/Runner/Assets.xcassets/AppIcon-prod.appiconset/1024.png",
        ]);
        assert_eq!(
            best(&found, "Shop").as_deref(),
            Some("ios/Runner/Assets.xcassets/AppIcon-prod.appiconset")
        );
        let found = files(&[
            "ios/Runner/Assets.xcassets/AppIcon-staging.appiconset/1024.png",
            "android/app/src/main/res/mipmap-hdpi/launcher_icon.webp",
        ]);
        assert_eq!(
            best(&found, "Shop").as_deref(),
            Some("android/app/src/main/res/mipmap-hdpi/launcher_icon.webp")
        );
    }

    #[test]
    fn the_main_app_beats_examples_watches_and_libraries() {
        let found = files(&[
            "example/ios/Runner/Assets.xcassets/AppIcon.appiconset/1024.png",
            "ios/Pods/Lib/Assets.xcassets/AppIcon.appiconset/1024.png",
            "ios/Shop Watch App/Assets.xcassets/AppIcon.appiconset/1024.png",
            "ios/Shop/Assets.xcassets/AppIcon.appiconset/1024.png",
        ]);
        assert_eq!(
            best(&found, "Shop").as_deref(),
            Some("ios/Shop/Assets.xcassets/AppIcon.appiconset")
        );
        assert_eq!(candidates(&found, "Shop").len(), 3);
    }

    #[test]
    fn apps_that_share_a_repository_get_their_own_icon() {
        let found = files(&[
            "apps/coin/ios/Runner/Assets.xcassets/AppIcon.appiconset/1024.png",
            "apps/kite/ios/Runner/Assets.xcassets/AppIcon.appiconset/1024.png",
        ]);
        assert!(best(&found, "Kite").unwrap().starts_with("apps/kite/"));
        assert!(
            best(&found, "Coin Flutter")
                .unwrap()
                .starts_with("apps/coin/")
        );
    }

    #[test]
    fn a_native_project_needs_no_platform_folder() {
        let found = files(&[
            "Shop/Assets.xcassets/AppIcon.appiconset/icon.png",
            "app/src/main/ic_launcher-playstore.png",
        ]);
        assert_eq!(candidates(&found, "Shop").len(), 2);
    }

    #[test]
    fn a_set_shows_its_largest_light_image() {
        let images = ["a/dark.png", "a/small.png", "a/large.png"].map(String::from);
        let contents = r#"{"images":[
            {"filename":"small.png","size":"60x60","scale":"3x"},
            {"filename":"large.png","size":"1024x1024"},
            {"filename":"dark.png","size":"1024x1024","appearances":[{"value":"dark"}]},
            {"size":"20x20","scale":"2x"}]}"#;
        assert_eq!(
            image_in_set(Some(contents), &images).as_deref(),
            Some("a/large.png")
        );
        let images = [
            "a/Icon-App-83.5x83.5@2x.png",
            "a/Icon-App-1024x1024@1x.png",
            "a/Icon-1024-dark.png",
        ]
        .map(String::from);
        assert_eq!(
            image_in_set(None, &images).as_deref(),
            Some("a/Icon-App-1024x1024@1x.png")
        );
    }

    #[test]
    fn only_icon_files_ask_for_another_look() {
        assert!(is_icon_path(&format!("{IOS}/Contents.json")));
        assert!(is_icon_path(
            "android/app/src/main/res/mipmap-hdpi/ic_launcher.png"
        ));
        assert!(!is_icon_path("assets/images/banner.png"));
        assert!(!is_icon_path("lib/main.dart"));
    }
}
