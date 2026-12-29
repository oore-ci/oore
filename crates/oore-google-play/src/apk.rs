//! Read the version from an APK.
//!
//! Its `AndroidManifest.xml` is Android's binary XML: a pool of strings, a
//! table with the resource ID of each attribute name, then the elements.
//! `manifest` is the first one, so nothing after it is read.

use std::path::Path;

use anyhow::{Context, bail};

use crate::aab::{read_zip_entry, u16_at, u32_at};

const MANIFEST_ENTRY: &str = "AndroidManifest.xml";
const STRING_POOL: u16 = 0x0001;
const START_ELEMENT: u16 = 0x0102;
const RESOURCE_MAP: u16 = 0x0180;
const VERSION_CODE_ID: u32 = 0x0101_021b;
const VERSION_NAME_ID: u32 = 0x0101_021c;
const TYPE_STRING: u8 = 0x03;
const TYPE_INT_DEC: u8 = 0x10;
const TYPE_INT_HEX: u8 = 0x11;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkVersion {
    pub code: i64,
    /// Missing when the app takes its name from a resource.
    pub name: Option<String>,
}

/// Read `android:versionCode` and `android:versionName` from an APK.
pub fn read_apk_version(path: &Path) -> anyhow::Result<ApkVersion> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    read_zip_entry(&mut file, MANIFEST_ENTRY)
        .and_then(|manifest| parse_version(&manifest))
        .with_context(|| format!("failed to read the manifest in {}", path.display()))
}

fn parse_version(xml: &[u8]) -> anyhow::Result<ApkVersion> {
    let (mut strings, mut ids): (&[u8], &[u8]) = (&[], &[]);
    let mut cursor = usize::from(u16_at(xml, 2)?);
    while cursor < xml.len() {
        let size = u32_at(xml, cursor + 4)? as usize;
        // A chunk holds at least its own header, so the loop always moves on.
        let chunk = (size >= 8)
            .then(|| xml.get(cursor..cursor.checked_add(size)?))
            .flatten()
            .context("truncated binary XML")?;
        match u16_at(chunk, 0)? {
            STRING_POOL => strings = chunk,
            RESOURCE_MAP => ids = chunk.get(8..).unwrap_or_default(),
            START_ELEMENT => return manifest_version(chunk, strings, ids),
            _ => {}
        }
        cursor += size;
    }
    bail!("the manifest has no elements")
}

fn manifest_version(element: &[u8], strings: &[u8], ids: &[u8]) -> anyhow::Result<ApkVersion> {
    // The node's own header, then the element's: namespace, name, and where
    // its attributes are.
    let body = usize::from(u16_at(element, 2)?);
    let start = body + usize::from(u16_at(element, body + 8)?);
    let size = usize::from(u16_at(element, body + 10)?);
    let (mut code, mut name) = (None, None);
    for index in 0..usize::from(u16_at(element, body + 12)?) {
        // Namespace, name and raw value, then the typed value: its size (2),
        // a zero, its type and its data.
        let attribute = start + index * size;
        let Ok(id) = u32_at(ids, u32_at(element, attribute + 4)? as usize * 4) else {
            continue;
        };
        let kind = *element.get(attribute + 15).context("truncated attribute")?;
        let data = u32_at(element, attribute + 16)?;
        match (id, kind) {
            (VERSION_CODE_ID, TYPE_INT_DEC | TYPE_INT_HEX) => code = Some(i64::from(data)),
            (VERSION_NAME_ID, TYPE_STRING) => name = Some(pool_string(strings, data as usize)?),
            _ => {}
        }
    }
    Ok(ApkVersion {
        code: code.context("the manifest has no versionCode")?,
        name: name.filter(|name| !name.is_empty()),
    })
}

fn pool_string(pool: &[u8], index: usize) -> anyhow::Result<String> {
    const UTF8: u32 = 1 << 8;
    if index >= u32_at(pool, 8)? as usize {
        bail!("no string {index} in the manifest");
    }
    let offsets = usize::from(u16_at(pool, 2)?);
    let at = u32_at(pool, 20)? as usize + u32_at(pool, offsets + index * 4)? as usize;
    let text = pool.get(at..).context("truncated string")?;
    if u32_at(pool, 16)? & UTF8 != 0 {
        // The length in characters, then in bytes; each takes a second byte
        // when the first has its high bit set.
        let length = |at: usize| -> anyhow::Result<(usize, usize)> {
            let first = usize::from(*text.get(at).context("truncated string")?);
            if first & 0x80 == 0 {
                return Ok((first, at + 1));
            }
            let second = usize::from(*text.get(at + 1).context("truncated string")?);
            Ok(((first & 0x7f) << 8 | second, at + 2))
        };
        let (_, at) = length(0)?;
        let (bytes, at) = length(at)?;
        let bytes = text.get(at..at + bytes).context("truncated string")?;
        return Ok(String::from_utf8_lossy(bytes).into_owned());
    }
    let units = usize::from(u16_at(text, 0)?);
    if units & 0x8000 != 0 {
        bail!("a string in the manifest is too long");
    }
    let units: Vec<u16> = (0..units)
        .map(|unit| u16_at(text, 2 + unit * 2))
        .collect::<anyhow::Result<_>>()?;
    Ok(String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Made by `aapt2 link` from a manifest with only a version.
    fn sample() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/manifest-only.apk")
    }

    #[test]
    fn reads_the_version_aapt_wrote() {
        assert_eq!(
            read_apk_version(&sample()).unwrap(),
            ApkVersion {
                code: 4_210_007,
                name: Some("4.2.0".to_string()),
            }
        );
    }

    #[test]
    fn a_broken_manifest_is_an_error() {
        let mut file = std::fs::File::open(sample()).unwrap();
        let manifest = read_zip_entry(&mut file, MANIFEST_ENTRY).unwrap();
        for length in 0..manifest.len() {
            // Cut short, it may still hold the version, but never panics.
            let _ = parse_version(&manifest[..length]);
        }
        for at in 0..manifest.len() {
            let mut broken = manifest.clone();
            broken[at] = 0xff;
            let _ = parse_version(&broken);
        }
        assert!(parse_version(&[]).is_err());
    }
}
