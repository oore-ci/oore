//! What a test gives Oore to build: a git repository on this machine, and
//! an App Bundle small enough to write by hand.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const ANDROID_NAMESPACE: &str = "http://schemas.android.com/apk/res/android";

/// A git repository with one branch, `main`.
pub struct Repo {
    pub path: PathBuf,
}

impl Repo {
    /// A new repository at `path` whose first commit holds `files`, each a
    /// path in the repository and its content.
    pub fn create(path: PathBuf, files: &[(&str, &[u8])]) -> Self {
        fs::create_dir_all(&path).expect("create the repository folder");
        let repo = Self { path };
        repo.git(&["init", "--quiet", "--initial-branch", "main"]);
        repo.commit("first commit", files);
        repo
    }

    /// Writes `files` and commits them to `main`. Returns the commit.
    pub fn commit(&self, message: &str, files: &[(&str, &[u8])]) -> String {
        for (name, content) in files {
            let file = self.path.join(name);
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent).expect("create a folder in the repository");
            }
            fs::write(&file, content).expect("write a file in the repository");
        }
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--message", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// Runs git in the repository, with no setting of the developer's, and
    /// returns what it printed.
    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args([
                "-c",
                "user.name=Whole Release",
                "-c",
                "user.email=tests@oore.invalid",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}

/// A PNG picture of one grey shade.
#[allow(dead_code, reason = "only the targets of the two stores use it")]
pub fn picture(width: u32, height: u32, shade: u8, transparent: bool) -> Vec<u8> {
    let pixel = image::Rgba([shade, shade, shade, 255]);
    let picture = image::DynamicImage::from(image::RgbaImage::from_pixel(width, height, pixel));
    let mut bytes = std::io::Cursor::new(Vec::new());
    if transparent {
        picture.write_to(&mut bytes, image::ImageFormat::Png)
    } else {
        picture
            .to_rgb8()
            .write_to(&mut bytes, image::ImageFormat::Png)
    }
    .expect("write a picture");
    bytes.into_inner()
}

/// A `.oore.yaml` (version 2) whose Android build is `script`, a shell
/// script, and whose artifacts are the files matching `artifacts`. `publish`
/// is the YAML of the target's `publish`, or empty.
pub fn android_pipeline(script: &str, artifacts: &str, publish: &str) -> String {
    let mut yaml = String::from("version: 2\ntargets:\n  android:\n    build: |\n");
    for line in script.lines() {
        yaml.push_str(&format!("      {line}\n"));
    }
    yaml.push_str(&format!("    artifacts: ['{artifacts}']\n"));
    if !publish.is_empty() {
        yaml.push_str(&format!("    publish: {publish}\n"));
    }
    yaml
}

/// Where Flutter leaves a release App Bundle, and where Oore looks for it.
pub const BUNDLE_PATH: &str = "build/app/outputs/bundle/release/app-release.aab";

/// The build script of a stand-in for `flutter build appbundle`: it copies
/// the bundle committed at `fixtures/app-release.aab` to [`BUNDLE_PATH`].
pub fn copy_bundle_script() -> String {
    let dir = Path::new(BUNDLE_PATH)
        .parent()
        .unwrap()
        .display()
        .to_string();
    format!("mkdir -p {dir}\ncp fixtures/app-release.aab {BUNDLE_PATH}\necho \"bundle ready\"")
}

/// The smallest Android App Bundle that names an app: a zip archive whose
/// `base/manifest/AndroidManifest.xml` is the manifest as aapt2 writes it (a
/// protobuf `XmlNode`) with the package, `versionCode` and `versionName`.
/// It holds no code, so nothing could install it.
pub fn app_bundle(package: &str, version_code: u32, version_name: &str) -> Vec<u8> {
    // Primitive { int_decimal_value = 6 } inside Item { prim = 7 }.
    let mut primitive = Vec::new();
    varint(6 << 3, &mut primitive);
    varint(u64::from(version_code), &mut primitive);
    let mut compiled_code = Vec::new();
    bytes_field(7, &primitive, &mut compiled_code);

    // XmlElement { name = 3, attribute = 4 } inside XmlNode { element = 1 }.
    let mut element = Vec::new();
    bytes_field(3, b"manifest", &mut element);
    bytes_field(4, &attribute("", "package", package, None), &mut element);
    bytes_field(
        4,
        &attribute(
            ANDROID_NAMESPACE,
            "versionCode",
            &version_code.to_string(),
            Some(&compiled_code),
        ),
        &mut element,
    );
    bytes_field(
        4,
        &attribute(ANDROID_NAMESPACE, "versionName", version_name, None),
        &mut element,
    );
    let mut node = Vec::new();
    bytes_field(1, &element, &mut node);
    zip_of(&[("base/manifest/AndroidManifest.xml", &node)])
}

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A protobuf field of wire type 2: a length and that many bytes.
fn bytes_field(number: u64, payload: &[u8], out: &mut Vec<u8>) {
    varint(number << 3 | 2, out);
    varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

/// XmlAttribute { namespace_uri = 1, name = 2, value = 3, compiled_item = 6 }.
fn attribute(namespace: &str, name: &str, value: &str, compiled: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    if !namespace.is_empty() {
        bytes_field(1, namespace.as_bytes(), &mut out);
    }
    bytes_field(2, name.as_bytes(), &mut out);
    bytes_field(3, value.as_bytes(), &mut out);
    if let Some(compiled) = compiled {
        bytes_field(6, compiled, &mut out);
    }
    out
}

/// CRC-32 as zip uses it.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// A zip archive of `entries`, stored without compression.
fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        // What the local header and the directory entry share: version
        // needed, flags, method (stored), time, date, CRC, sizes, name length.
        let mut common = Vec::new();
        common.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        common.extend_from_slice(&crc32(data).to_le_bytes());
        common.extend_from_slice(&(data.len() as u32).to_le_bytes());
        common.extend_from_slice(&(data.len() as u32).to_le_bytes());
        common.extend_from_slice(&(name.len() as u16).to_le_bytes());

        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&common);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        directory.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        directory.extend_from_slice(&[20, 0]);
        directory.extend_from_slice(&common);
        // Extra length, comment length, disk, internal and external attributes.
        directory.extend_from_slice(&[0; 12]);
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let directory_offset = out.len() as u32;
    out.extend_from_slice(&directory);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(directory.len() as u32).to_le_bytes());
    out.extend_from_slice(&directory_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
