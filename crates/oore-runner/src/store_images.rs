//! Store pictures from the repository, in fastlane's folders: screenshots,
//! icon and graphics for Google Play, screenshots for the App Store. Read
//! and checked before anything goes to a store, so a picture the store would
//! refuse stops the upload instead of a release in review.

use std::cell::Cell;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use image::{ImageDecoder, ImageFormat, ImageReader};
use oore_google_play::ListingImages;
use tempfile::TempDir;

/// The file with the App Store screenshots that a build leaves for the
/// daemon, which sets them on the version Apple is asked to review.
pub(crate) const APP_STORE_ARCHIVE_NAME: &str = "app-store-screenshots.tar";

/// The largest picture that is read at all. Google Play takes less.
const MOST_BYTES: u64 = oore_contract::MAX_APP_STORE_SCREENSHOT_BYTES;
/// More language folders than either store has languages.
const MOST_LANGUAGES: usize = 100;
/// More than ten pictures for every display Apple has.
const MOST_IN_A_FOLDER: usize = 250;

/// The most that one build's pictures may take together.
const MOST_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const COPIES_PREFIX: &str = "oore-pictures-";
/// Older than any upload: what a runner that was killed left behind.
const STALE_COPIES: Duration = Duration::from_hours(24);

/// The repository a build's pictures are read from, and where the checked
/// copies go that are sent. A picture is opened once: what was checked is
/// what the store gets.
struct Source {
    root: PathBuf,
    copies: TempDir,
    copied: Cell<u64>,
    count: Cell<usize>,
}

fn remove_stale_copies(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let stale = entry
            .file_name()
            .to_string_lossy()
            .starts_with(COPIES_PREFIX)
            && entry
                .metadata()
                .and_then(|found| found.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE_COPIES));
        if stale && let Err(error) = fs::remove_dir_all(entry.path()) {
            eprintln!(
                "Warning: could not remove {}: {error}",
                entry.path().display()
            );
        }
    }
}

impl Source {
    fn new(workspace: &Path) -> anyhow::Result<Self> {
        remove_stale_copies(&std::env::temp_dir());
        Ok(Self {
            root: workspace.canonicalize()?,
            copies: tempfile::Builder::new().prefix(COPIES_PREFIX).tempdir()?,
            copied: Cell::new(0),
            count: Cell::new(0),
        })
    }

    /// `path` with its links followed. Store pictures are public and the
    /// runner's own files are not, so a link that leaves the repository is
    /// refused.
    fn resolve(&self, path: &Path) -> anyhow::Result<PathBuf> {
        let resolved = path
            .canonicalize()
            .with_context(|| format!("failed to read {}", path.display()))?;
        ensure!(
            resolved.starts_with(&self.root),
            "{} resolves outside the repository",
            path.display()
        );
        Ok(resolved)
    }

    fn open(&self, path: &Path) -> anyhow::Result<fs::File> {
        let resolved = self.resolve(path)?;
        let mut opened = crate::open_dir_no_follow(&self.root)?;
        let mut parts = resolved.strip_prefix(&self.root)?.iter().peekable();
        while let Some(part) = parts.next() {
            opened = crate::openat_no_follow(&opened, part, parts.peek().is_some())
                .with_context(|| format!("failed to read {}", path.display()))?;
        }
        ensure!(
            opened.metadata()?.is_file(),
            "{} is not a file",
            path.display()
        );
        Ok(opened)
    }

    /// Copies `path` and returns the copy, open at its start.
    fn copy(&self, path: &Path) -> anyhow::Result<(PathBuf, fs::File, u64)> {
        let mut limited = self.open(path)?.take(MOST_BYTES + 1);
        // A folder for each: names repeat from language to language.
        let folder = self.copies.path().join(self.count.get().to_string());
        self.count.update(|count| count + 1);
        fs::create_dir(&folder)?;
        let copy = folder.join(path.file_name().unwrap_or_default());
        let mut to = fs::File::create_new(&copy)?;
        let bytes = std::io::copy(&mut limited, &mut to)
            .with_context(|| format!("failed to read {}", path.display()))?;
        ensure!(
            bytes <= MOST_BYTES,
            "{} is larger than {} MB",
            path.display(),
            MOST_BYTES / (1024 * 1024)
        );
        self.copied.update(|copied| copied + bytes);
        ensure!(
            self.copied.get() <= MOST_TOTAL_BYTES,
            "the store pictures are larger than {} GB together",
            MOST_TOTAL_BYTES / (1024 * 1024 * 1024)
        );
        drop(to);
        let file = fs::File::open(&copy)?;
        Ok((copy, file, bytes))
    }
}

struct Picture {
    path: PathBuf,
    copy: PathBuf,
    format: ImageFormat,
    width: u32,
    height: u32,
    has_alpha: bool,
    bytes: u64,
}

impl Picture {
    /// Copies a picture and reads its header.
    fn read(source: &Source, path: PathBuf) -> anyhow::Result<Self> {
        let (copy, file, bytes) = source.copy(&path)?;
        // By content alone: a Git LFS pointer is no picture, whatever its name.
        let reader = ImageReader::new(std::io::BufReader::new(file)).with_guessed_format()?;
        let format = reader
            .format()
            .filter(|format| matches!(format, ImageFormat::Png | ImageFormat::Jpeg))
            .with_context(|| format!("{} is not a PNG or JPEG picture", path.display()))?;
        let decoder = reader
            .into_decoder()
            .with_context(|| format!("{} is damaged", path.display()))?;
        let (width, height) = decoder.dimensions();
        Ok(Self {
            has_alpha: decoder.color_type().has_alpha(),
            path,
            copy,
            format,
            width,
            height,
            bytes,
        })
    }

    fn size(&self) -> String {
        format!("{} x {} pixels", self.width, self.height)
    }
}

fn is_picture_name(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg"
            )
        })
}

/// `path` without its extension, in lower case.
fn stem(path: &Path) -> String {
    path.with_extension("")
        .to_string_lossy()
        .to_ascii_lowercase()
}

/// Whether `path` is a folder of the repository. A link to nothing is an
/// error, so a folder that went missing is not taken for one that was never
/// there.
fn is_folder(source: &Source, path: &Path) -> anyhow::Result<bool> {
    match fs::metadata(path) {
        Ok(found) if found.is_dir() => source.resolve(path).map(|_| true),
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            Ok(false)
        }
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// The pictures of a folder in the order the store shows them, by file name.
/// As in fastlane, a picture with a framed copy (`home_framed.png` beside
/// `home.png`) gives way to it.
fn picture_paths(source: &Source, dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    if !is_folder(source, dir)? {
        return Ok(paths);
    }
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let path = entry?.path();
        if !path.is_dir() && is_picture_name(&path) {
            paths.push(path);
        }
    }
    let framed: Vec<String> = paths
        .iter()
        .filter_map(|path| stem(path).strip_suffix("_framed").map(str::to_string))
        .collect();
    paths.retain(|path| !framed.contains(&stem(path)));
    ensure!(
        paths.len() <= MOST_IN_A_FOLDER,
        "{} has more than {MOST_IN_A_FOLDER} pictures",
        dir.display()
    );
    paths.sort();
    Ok(paths)
}

/// The language folders of `dir`: folders named by a language tag such as
/// `en-US` or `zh-Hans`. Others, such as fastlane's `default`, `appleTV` and
/// `iMessage`, are left alone.
fn language_dirs(source: &Source, dir: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    ensure!(is_folder(source, dir)?, "{} is not a folder", dir.display());
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let mut parts = name.split('-');
        let is_language = parts.next().is_some_and(|language| {
            (2..=3).contains(&language.len())
                && language.bytes().all(|byte| byte.is_ascii_lowercase())
        }) && parts.all(|part| {
            (2..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
        if is_language && is_folder(source, &path)? {
            found.push((name.to_string(), path));
        }
        ensure!(
            found.len() <= MOST_LANGUAGES,
            "{} has more than {MOST_LANGUAGES} language folders",
            dir.display()
        );
    }
    found.sort();
    Ok(found)
}

/// Google Play's screenshot types and the longest side each takes.
const PLAY_SCREENSHOTS: [(&str, u32); 5] = [
    ("phoneScreenshots", 3840),
    ("sevenInchScreenshots", 7680),
    ("tenInchScreenshots", 7680),
    ("tvScreenshots", 3840),
    ("wearScreenshots", 3840),
];
/// Google Play's single pictures and the size each must have.
const PLAY_GRAPHICS: [(&str, u32, u32); 3] = [
    ("icon", 512, 512),
    ("featureGraphic", 1024, 500),
    ("tvBanner", 1280, 720),
];
const PLAY_MOST_SCREENSHOTS: usize = 8;
const PLAY_SHORTEST_SIDE: u32 = 320;
const PLAY_MOST_BYTES: u64 = 8 * 1024 * 1024;
const PLAY_MOST_ICON_BYTES: u64 = 1024 * 1024;

fn mime(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "image/jpeg",
        _ => "image/png",
    }
}

/// The checked pictures of a Google Play listing. Their files last as long
/// as this does.
#[derive(Default)]
pub(crate) struct PlayImages {
    pub(crate) sets: Vec<ListingImages>,
    _copies: Option<TempDir>,
}

/// Reads the pictures of a Google Play listing: under each
/// `<dir>/<language>/images`, a folder per screenshot type such as
/// `phoneScreenshots`, and `icon`, `featureGraphic` and `tvBanner` files. A
/// type without a picture is left out, so the store keeps what it has; no
/// picture at all is an error. The limits are those of
/// <https://support.google.com/googleplay/android-developer/answer/9866151>.
pub(crate) fn read_play_images(workspace: &Path, relative: &str) -> anyhow::Result<PlayImages> {
    let source = Source::new(workspace)?;
    let mut found = Vec::new();
    for (language, dir) in language_dirs(&source, &workspace.join(relative))? {
        let images = dir.join("images");
        let mut add = |image_type: &'static str, pictures: Vec<Picture>| {
            if !pictures.is_empty() {
                found.push(ListingImages {
                    language: language.clone(),
                    image_type,
                    files: pictures
                        .into_iter()
                        .map(|picture| (picture.copy, mime(picture.format)))
                        .collect(),
                });
            }
        };
        for (image_type, longest) in PLAY_SCREENSHOTS {
            let folder = images.join(image_type);
            let mut pictures = Vec::new();
            for path in picture_paths(&source, &folder)? {
                let picture = Picture::read(&source, path)?;
                let sides = [picture.width, picture.height];
                if sides
                    .iter()
                    .any(|side| !(PLAY_SHORTEST_SIDE..=longest).contains(side))
                {
                    bail!(
                        "{} is {}; Google Play takes {PLAY_SHORTEST_SIDE} to {longest} pixels a side for {image_type}",
                        picture.path.display(),
                        picture.size()
                    );
                }
                check_play_bytes(&picture, PLAY_MOST_BYTES)?;
                pictures.push(picture);
            }
            ensure!(
                pictures.len() <= PLAY_MOST_SCREENSHOTS,
                "{} has {} pictures; Google Play takes at most {PLAY_MOST_SCREENSHOTS}",
                folder.display(),
                pictures.len()
            );
            add(image_type, pictures);
        }
        let single = picture_paths(&source, &images)?;
        for (image_type, width, height) in PLAY_GRAPHICS {
            let mut named = single
                .iter()
                .filter(|path| path.file_stem().is_some_and(|stem| stem == image_type));
            let Some(path) = named.next() else { continue };
            ensure!(
                named.next().is_none(),
                "{} has more than one {image_type} picture; keep one",
                images.display()
            );
            let picture = Picture::read(&source, path.clone())?;
            ensure!(
                (picture.width, picture.height) == (width, height),
                "{} is {}; Google Play takes {width} x {height} for {image_type}",
                path.display(),
                picture.size()
            );
            let most = if image_type == "icon" {
                PLAY_MOST_ICON_BYTES
            } else {
                PLAY_MOST_BYTES
            };
            check_play_bytes(&picture, most)?;
            add(image_type, vec![picture]);
        }
    }
    ensure!(
        !found.is_empty(),
        "`screenshots` is on, but {relative} has no pictures. They go in {relative}/<language>/images, such as {relative}/en-US/images/phoneScreenshots/1.png."
    );
    Ok(PlayImages {
        sets: found,
        _copies: Some(source.copies),
    })
}

fn check_play_bytes(picture: &Picture, most: u64) -> anyhow::Result<()> {
    ensure!(
        picture.bytes <= most,
        "{} is {:.1} MB; Google Play takes at most {} MB",
        picture.path.display(),
        picture.bytes as f64 / (1024.0 * 1024.0),
        most / (1024 * 1024)
    );
    Ok(())
}

const APP_STORE_MOST_SCREENSHOTS: usize = 10;

/// Apple's `ScreenshotDisplayType` for a portrait size. Sizes from
/// <https://developer.apple.com/help/app-store-connect/reference/app-information/screenshot-specifications/>;
/// Apple's names are older than its largest phones, so the 6.9-inch display
/// is `APP_IPHONE_67`.
fn display_type(file_name: &str, width: u32, height: u32) -> Option<&'static str> {
    // Landscape is the same display on its side, but for the older displays
    // where the status bar takes from the short side.
    let (short, long) = (width.min(height), width.max(height));
    let landscape = width > height;
    Some(match (short, long) {
        (1260, 2736) | (1290, 2796) | (1320, 2868) => "APP_IPHONE_67",
        (1284, 2778) | (1242, 2688) => "APP_IPHONE_65",
        (1179, 2556) | (1206, 2622) => "APP_IPHONE_61",
        (1170, 2532) | (1125, 2436) | (1080, 2340) => "APP_IPHONE_58",
        (1242, 2208) => "APP_IPHONE_55",
        (750, 1334) => "APP_IPHONE_47",
        (640, 1136) => "APP_IPHONE_40",
        (640, 1096) if !landscape => "APP_IPHONE_40",
        (600, 1136) if landscape => "APP_IPHONE_40",
        (640, 960) => "APP_IPHONE_35",
        (640, 920) if !landscape => "APP_IPHONE_35",
        (600, 960) if landscape => "APP_IPHONE_35",
        // Two displays share this size; as in fastlane, only the file name
        // can ask for the older one.
        (2048, 2732) if is_second_generation(file_name) => "APP_IPAD_PRO_129",
        (2064, 2752) | (2048, 2732) => "APP_IPAD_PRO_3GEN_129",
        (1488, 2266) | (1512, 2316) | (1668, 2420) | (1668, 2388) | (1640, 2360) => {
            "APP_IPAD_PRO_3GEN_11"
        }
        (1668, 2224) => "APP_IPAD_105",
        (1536, 2048) | (768, 1024) => "APP_IPAD_97",
        (1536, 2008) | (768, 1004) if !landscape => "APP_IPAD_97",
        (1496, 2048) | (748, 1024) if landscape => "APP_IPAD_97",
        (422, 514) | (410, 502) if !landscape => "APP_WATCH_ULTRA",
        (416, 496) if !landscape => "APP_WATCH_SERIES_10",
        (396, 484) if !landscape => "APP_WATCH_SERIES_7",
        (368, 448) if !landscape => "APP_WATCH_SERIES_4",
        (312, 390) if !landscape => "APP_WATCH_SERIES_3",
        _ => return None,
    })
}

fn is_second_generation(file_name: &str) -> bool {
    let name = file_name.to_ascii_lowercase();
    name.contains("app_ipad_pro_129") || (name.contains("12.9") && name.contains("2nd generation"))
}

/// One App Store screenshot, checked.
pub(crate) struct AppStoreScreenshot {
    pub(crate) locale: String,
    pub(crate) display_type: &'static str,
    pub(crate) file_name: String,
    copy: PathBuf,
}

/// The checked App Store screenshots. Their files last as long as this does.
pub(crate) struct AppStoreScreenshots {
    pub(crate) shots: Vec<AppStoreScreenshot>,
    _copies: TempDir,
}

/// Reads the App Store screenshots that go with `listing_dir`: fastlane keeps
/// them beside the text, so `fastlane/metadata` goes with
/// `fastlane/screenshots/<language>/*.png`. Sorted by language and display,
/// then in the order the store shows them. None at all is an error.
pub(crate) fn read_app_store_screenshots(
    workspace: &Path,
    listing_dir: &str,
) -> anyhow::Result<AppStoreScreenshots> {
    let source = Source::new(workspace)?;
    let relative = Path::new(listing_dir.trim_end_matches('/')).with_file_name("screenshots");
    let dir = workspace.join(&relative);
    let languages = if is_folder(&source, &dir)? {
        language_dirs(&source, &dir)?
    } else {
        Vec::new()
    };
    let mut found = Vec::new();
    for (locale, folder) in languages {
        let mut shots = Vec::new();
        for path in picture_paths(&source, &folder)? {
            let picture = Picture::read(&source, path)?;
            let shown = picture.path.display();
            let file_name = picture
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .with_context(|| format!("{shown} has a name that is not UTF-8"))?
                .to_string();
            // Apple goes by the extension.
            let is_png = file_name.to_ascii_lowercase().ends_with(".png");
            ensure!(
                is_png == (picture.format == ImageFormat::Png),
                "{shown} is not the kind of picture its extension says"
            );
            ensure!(
                !picture.has_alpha,
                "{shown} has an alpha channel, which App Store Connect refuses. Save it without transparency."
            );
            let display_type = display_type(&file_name, picture.width, picture.height)
                .with_context(|| {
                    format!(
                        "{shown} is {}, which is no screenshot size App Store Connect's API takes. Sizes: https://developer.apple.com/help/app-store-connect/reference/app-information/screenshot-specifications/",
                        picture.size()
                    )
                })?;
            shots.push(AppStoreScreenshot {
                locale: locale.clone(),
                display_type,
                file_name,
                copy: picture.copy,
            });
        }
        // Stable, so each display keeps its order.
        shots.sort_by_key(|shot| shot.display_type);
        for set in shots.chunk_by(|a, b| a.display_type == b.display_type) {
            ensure!(
                set.len() <= APP_STORE_MOST_SCREENSHOTS,
                "{} has {} screenshots for {}; App Store Connect takes at most {APP_STORE_MOST_SCREENSHOTS}",
                folder.display(),
                set.len(),
                set[0].display_type
            );
        }
        found.extend(shots);
    }
    let shown = relative.display();
    ensure!(
        !found.is_empty(),
        "`screenshots` is on, but {shown} has no screenshots. They go in {shown}/<language>, such as {shown}/en-US/1.png, beside the `listing_dir` folder."
    );
    Ok(AppStoreScreenshots {
        shots: found,
        _copies: source.copies,
    })
}

/// Packs the screenshots for the daemon as `<language>/<display>/<file>`, in
/// store order. The same pictures always make the same file.
pub(crate) fn pack_app_store_screenshots(
    found: &AppStoreScreenshots,
    archive: &Path,
) -> anyhow::Result<()> {
    if let Some(parent) = archive.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tar = tar::Builder::new(std::io::BufWriter::new(fs::File::create(archive)?));
    for shot in &found.shots {
        let file = fs::File::open(&shot.copy)
            .with_context(|| format!("failed to read {}", shot.copy.display()))?;
        let mut header = tar::Header::new_gnu();
        header.set_size(file.metadata()?.len());
        header.set_mode(0o644);
        let name = format!("{}/{}/{}", shot.locale, shot.display_type, shot.file_name);
        tar.append_data(&mut header, name, file)?;
    }
    std::io::Write::flush(&mut tar.into_inner()?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    fn picture(root: &Path, path: &str, width: u32, height: u32, color: ExtendedColorType) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes =
            vec![7; width as usize * height as usize * usize::from(color.bits_per_pixel()) / 8];
        PngEncoder::new(fs::File::create(path).unwrap())
            .write_image(&bytes, width, height, color)
            .unwrap();
    }

    fn rgb(root: &Path, path: &str, width: u32, height: u32) {
        picture(root, path, width, height, ExtendedColorType::Rgb8);
    }

    #[test]
    fn play_pictures_are_read_by_language_and_type_in_name_order() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        rgb(root, "m/en-US/images/phoneScreenshots/2.png", 400, 800);
        rgb(root, "m/en-US/images/phoneScreenshots/1.png", 400, 800);
        rgb(
            root,
            "m/en-US/images/phoneScreenshots/1_framed.png",
            400,
            800,
        );
        rgb(root, "m/en-US/images/icon.png", 512, 512);
        rgb(root, "m/fonts/images/icon.png", 1, 1);
        fs::create_dir_all(root.join("m/de-DE/images/wearScreenshots")).unwrap();

        let found = read_play_images(root, "m").unwrap();
        let named: Vec<(&str, &str, Vec<&str>)> = found
            .sets
            .iter()
            .map(|set| {
                let files = set
                    .files
                    .iter()
                    .map(|(copy, _)| copy.file_name().unwrap().to_str().unwrap())
                    .collect();
                (set.language.as_str(), set.image_type, files)
            })
            .collect();
        assert_eq!(
            named,
            [
                ("en-US", "phoneScreenshots", vec!["1_framed.png", "2.png"]),
                ("en-US", "icon", vec!["icon.png"]),
            ]
        );
    }

    #[test]
    fn play_pictures_google_refuses_are_refused_here_first() {
        for (path, width, height, says) in [
            ("phoneScreenshots/1.png", 100, 800, "320 to 3840 pixels"),
            ("icon.png", 500, 500, "takes 512 x 512 for icon"),
            ("featureGraphic.png", 500, 1024, "takes 1024 x 500"),
        ] {
            let root = tempfile::tempdir().unwrap();
            rgb(
                root.path(),
                &format!("m/en-US/images/{path}"),
                width,
                height,
            );
            let error = read_play_images(root.path(), "m")
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(says), "{error}");
        }
        let root = tempfile::tempdir().unwrap();
        for at in 1..=9 {
            let path = format!("m/en-US/images/tvScreenshots/{at}.png");
            rgb(root.path(), &path, 320, 320);
        }
        let error = read_play_images(root.path(), "m")
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("at most 8"), "{error}");
    }

    #[test]
    fn app_store_screenshots_are_sorted_into_displays_and_packed_the_same_each_time() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        fs::create_dir_all(root.join("fastlane/metadata/en-US")).unwrap();
        rgb(root, "fastlane/screenshots/en-US/2_home.png", 1320, 2868);
        rgb(root, "fastlane/screenshots/en-US/1_wide.png", 2868, 1320);
        rgb(root, "fastlane/screenshots/en-US/0_pad.png", 2064, 2752);
        rgb(root, "fastlane/screenshots/de-DE/1.png", 1284, 2778);
        rgb(root, "fastlane/screenshots/appleTV/1.png", 10, 10);

        let shots = read_app_store_screenshots(root, "fastlane/metadata/").unwrap();
        let (one, two) = (root.join("a/one.tar"), root.join("two.tar"));
        pack_app_store_screenshots(&shots, &one).unwrap();
        pack_app_store_screenshots(&shots, &two).unwrap();
        assert!(fs::read(&one).unwrap() == fs::read(&two).unwrap());
        let mut archive = tar::Archive::new(fs::File::open(&one).unwrap());
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().display().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "de-DE/APP_IPHONE_65/1.png",
                "en-US/APP_IPAD_PRO_3GEN_129/0_pad.png",
                "en-US/APP_IPHONE_67/1_wide.png",
                "en-US/APP_IPHONE_67/2_home.png",
            ]
        );
    }

    #[test]
    fn app_store_screenshots_apple_refuses_are_refused_here_first() {
        let refused = |plant: &dyn Fn(&Path)| {
            let root = tempfile::tempdir().unwrap();
            let workspace = root.path().join("workspace");
            fs::create_dir_all(&workspace).unwrap();
            plant(&workspace);
            read_app_store_screenshots(&workspace, "metadata")
                .err()
                .unwrap()
                .to_string()
        };
        let error = refused(&|root| rgb(root, "screenshots/en-US/1.png", 1000, 2000));
        assert!(error.contains("no screenshot size"), "{error}");
        let error = refused(&|root| {
            fs::create_dir_all(root.join("screenshots/en-US")).unwrap();
            std::os::unix::fs::symlink("gone.png", root.join("screenshots/en-US/1.png")).unwrap();
        });
        assert!(error.contains("failed to read"), "{error}");
        let error = refused(&|root| {
            std::os::unix::fs::symlink("gone", root.join("screenshots")).unwrap();
        });
        assert!(error.contains("failed to read"), "{error}");
        let error = refused(&|root| {
            let path = "screenshots/en-US/1.png";
            picture(root, path, 750, 1334, ExtendedColorType::Rgba8);
        });
        assert!(error.contains("alpha channel"), "{error}");
        let error = refused(&|root| rgb(root, "screenshots/en-US/1.jpg", 750, 1334));
        assert!(error.contains("its extension says"), "{error}");
        let error = refused(&|root| {
            fs::create_dir_all(root.join("screenshots/en-US")).unwrap();
            fs::write(
                root.join("screenshots/en-US/1.png"),
                "version https://git-lfs",
            )
            .unwrap();
        });
        assert!(error.contains("not a PNG or JPEG"), "{error}");
        let error = refused(&|root| {
            for at in 0..11 {
                rgb(root, &format!("screenshots/en-US/{at}.png"), 312, 390);
            }
        });
        assert!(error.contains("at most 10"), "{error}");
        let error = refused(&|root| {
            rgb(root, "../outside.png", 750, 1334);
            fs::create_dir_all(root.join("screenshots/en-US")).unwrap();
            let link = root.join("screenshots/en-US/1.png");
            std::os::unix::fs::symlink("../../../outside.png", link).unwrap();
        });
        assert!(error.contains("outside the repository"), "{error}");
    }

    #[test]
    fn a_folder_without_pictures_is_not_passed_over() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        // Beside the folders that are read, not in them.
        rgb(root, "m/en-US/phoneScreenshots/1.png", 400, 800);
        rgb(root, "m/screenshots/en-US/1.png", 640, 960);
        let error = read_play_images(root, "m").err().unwrap().to_string();
        assert!(error.contains("m/<language>/images"), "{error}");
        let error = read_app_store_screenshots(root, "m").err().unwrap();
        assert!(error.to_string().contains("screenshots/<language>"));
    }

    #[test]
    fn what_a_killed_runner_left_is_removed_after_a_day() {
        let dir = tempfile::tempdir().unwrap();
        for (name, hours) in [
            ("oore-pictures-old", 25),
            ("oore-pictures-new", 1),
            ("other", 25),
        ] {
            let path = dir.path().join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("1.png"), "").unwrap();
            let at = std::time::SystemTime::now() - Duration::from_hours(hours);
            fs::File::open(&path).unwrap().set_modified(at).unwrap();
        }
        remove_stale_copies(dir.path());
        assert!(!dir.path().join("oore-pictures-old").exists());
        assert!(dir.path().join("oore-pictures-new").exists());
        assert!(dir.path().join("other").exists());
    }

    #[test]
    fn what_was_checked_is_what_is_sent() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        rgb(root, "screenshots/en-US/1.png", 640, 960);
        rgb(root, "m/en-US/images/phoneScreenshots/1.png", 400, 800);
        let checked = [
            fs::read(root.join("screenshots/en-US/1.png")).unwrap(),
            fs::read(root.join("m/en-US/images/phoneScreenshots/1.png")).unwrap(),
        ];
        let app_store = read_app_store_screenshots(root, "metadata").unwrap();
        let play = read_play_images(root, "m").unwrap();
        fs::write(root.join("screenshots/en-US/1.png"), "changed").unwrap();
        fs::write(
            root.join("m/en-US/images/phoneScreenshots/1.png"),
            "changed",
        )
        .unwrap();

        let archive = root.join("out.tar");
        pack_app_store_screenshots(&app_store, &archive).unwrap();
        let mut archive = tar::Archive::new(fs::File::open(&archive).unwrap());
        let mut packed = Vec::new();
        let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
        entry.read_to_end(&mut packed).unwrap();
        assert!(packed == checked[0]);
        assert!(fs::read(&play.sets[0].files[0].0).unwrap() == checked[1]);
    }

    #[test]
    fn only_files_and_folders_of_the_repository_are_read() {
        let outside = tempfile::tempdir().unwrap();
        rgb(outside.path(), "en-US/1.png", 640, 960);
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let link = root.join("screenshots");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let read = || read_app_store_screenshots(root, "metadata").err().unwrap();
        assert!(read().to_string().contains("outside the repository"));

        fs::remove_file(&link).unwrap();
        fs::create_dir_all(link.join("en-US")).unwrap();
        // Reading a named pipe would wait for a writer for ever.
        let pipe = std::process::Command::new("mkfifo")
            .arg(link.join("en-US/1.png"))
            .status()
            .unwrap();
        assert!(pipe.success());
        assert!(read().to_string().contains("is not a file"));
    }

    #[test]
    fn landscape_is_the_same_display() {
        assert_eq!(display_type("a.png", 2868, 1320), Some("APP_IPHONE_67"));
        assert_eq!(display_type("a.png", 1136, 600), Some("APP_IPHONE_40"));
        assert_eq!(display_type("a.png", 600, 1136), None);
        assert_eq!(
            display_type("a.png", 2048, 2732),
            Some("APP_IPAD_PRO_3GEN_129")
        );
        assert_eq!(
            display_type("iPad Pro (12.9-inch) (2nd generation)-1.png", 2048, 2732),
            Some("APP_IPAD_PRO_129")
        );
    }
}
