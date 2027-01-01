//! Reading and writing Android App Bundles, as far as Play needs to tell
//! which app and version an upload is.
//!
//! A bundle is a zip archive. Its `base/manifest/AndroidManifest.xml` is the
//! manifest as an aapt2 protobuf `XmlNode`, in the format of
//! <https://developer.android.com/guide/app-bundle/app-bundle-format> and
//! aapt2's `Resources.proto`.

use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;

const MANIFEST_ENTRY: &str = "base/manifest/AndroidManifest.xml";
const ANDROID_NAMESPACE: &str = "http://schemas.android.com/apk/res/android";
const LOCAL_HEADER: u32 = 0x0403_4b50;
const DIRECTORY_HEADER: u32 = 0x0201_4b50;
const DIRECTORY_END: u32 = 0x0605_4b50;
/// The largest manifest read from an upload.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// What a bundle's manifest says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub package: String,
    pub version_code: i64,
    pub version_name: Option<String>,
}

/// The smallest bundle Play takes: a zip with a `BundleConfig.pb` and a base
/// module manifest that names `package`, `version_code` and the version name
/// `1.0.<version_code>`. Oore's own manifest reader accepts it too.
pub fn tiny_bundle(package: &str, version_code: i64) -> Vec<u8> {
    tiny_bundle_named(package, version_code, &format!("1.0.{version_code}"))
}

/// [`tiny_bundle`] with a version name of the caller's choice.
pub fn tiny_bundle_named(package: &str, version_code: i64, version_name: &str) -> Vec<u8> {
    // aapt2 writes a number both as text and as a compiled primitive:
    // Item.prim (7) holding Primitive.int_decimal_value (6).
    let mut primitive = Vec::new();
    varint(6 << 3, &mut primitive);
    varint(u64::from(version_code as u32), &mut primitive);
    let mut item = Vec::new();
    bytes_field(7, &primitive, &mut item);

    // XmlElement: name (3), attribute (4).
    let mut element = Vec::new();
    bytes_field(3, b"manifest", &mut element);
    for attribute in [
        attribute("", "package", package, None),
        attribute(
            ANDROID_NAMESPACE,
            "versionCode",
            &version_code.to_string(),
            Some(&item),
        ),
        attribute(ANDROID_NAMESPACE, "versionName", version_name, None),
    ] {
        bytes_field(4, &attribute, &mut element);
    }
    // XmlNode: element (1).
    let mut node = Vec::new();
    bytes_field(1, &element, &mut node);
    zip(&[("BundleConfig.pb", b"\x0a\x00"), (MANIFEST_ENTRY, &node)])
}

/// XmlAttribute: namespace_uri (1), name (2), value (3), compiled_item (6).
fn attribute(namespace: &str, name: &str, value: &str, item: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    if !namespace.is_empty() {
        bytes_field(1, namespace.as_bytes(), &mut out);
    }
    bytes_field(2, name.as_bytes(), &mut out);
    bytes_field(3, value.as_bytes(), &mut out);
    if let Some(item) = item {
        bytes_field(6, item, &mut out);
    }
    out
}

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn bytes_field(number: u64, payload: &[u8], out: &mut Vec<u8>) {
    varint(number << 3 | 2, out);
    varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

/// A zip archive of `entries`, each deflated.
fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, data) in entries {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).expect("deflate into memory");
        let compressed = encoder.finish().expect("deflate into memory");
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let offset = out.len() as u32;
        // Shared by the local and the directory header: version needed,
        // flags, method (8, deflate), time, date, CRC, sizes, name length,
        // extra length.
        let mut common = Vec::new();
        common.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0x21, 0]);
        common.extend_from_slice(&crc.sum().to_le_bytes());
        common.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        common.extend_from_slice(&(data.len() as u32).to_le_bytes());
        common.extend_from_slice(&(name.len() as u16).to_le_bytes());
        common.extend_from_slice(&0u16.to_le_bytes());

        out.extend_from_slice(&LOCAL_HEADER.to_le_bytes());
        out.extend_from_slice(&common);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&compressed);

        directory.extend_from_slice(&DIRECTORY_HEADER.to_le_bytes());
        directory.extend_from_slice(&[20, 0]);
        directory.extend_from_slice(&common);
        // Comment length, disk, internal and external attributes.
        directory.extend_from_slice(&[0; 10]);
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let directory_offset = out.len() as u32;
    out.extend_from_slice(&directory);
    out.extend_from_slice(&DIRECTORY_END.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(directory.len() as u32).to_le_bytes());
    out.extend_from_slice(&directory_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
    let raw = bytes.get(at..at + 2)?;
    Some(usize::from(u16::from_le_bytes([raw[0], raw[1]])))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let raw = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// The content of the zip entry `wanted`. `Err` says what is wrong with the
/// archive.
fn zip_entry(archive: &[u8], wanted: &str) -> Result<Vec<u8>, &'static str> {
    const NOT_A_ZIP: &str = "the file is not a zip archive";
    const BROKEN: &str = "the zip archive is damaged";
    // The end record is 22 bytes plus a comment of at most 64 KiB.
    let floor = archive.len().saturating_sub(22 + 65_535);
    let end = (floor..archive.len().saturating_sub(21))
        .rev()
        .find(|&at| u32_at(archive, at) == Some(DIRECTORY_END))
        .ok_or(NOT_A_ZIP)?;
    let size = u32_at(archive, end + 12).ok_or(BROKEN)? as usize;
    let start = u32_at(archive, end + 16).ok_or(BROKEN)? as usize;
    let directory = archive.get(start..start + size).ok_or(BROKEN)?;
    let mut at = 0;
    while at + 46 <= directory.len() {
        if u32_at(directory, at) != Some(DIRECTORY_HEADER) {
            return Err(BROKEN);
        }
        let method = u16_at(directory, at + 10).ok_or(BROKEN)?;
        let compressed = u32_at(directory, at + 20).ok_or(BROKEN)? as usize;
        let name_len = u16_at(directory, at + 28).ok_or(BROKEN)?;
        let extra_len = u16_at(directory, at + 30).ok_or(BROKEN)?;
        let comment_len = u16_at(directory, at + 32).ok_or(BROKEN)?;
        let local = u32_at(directory, at + 42).ok_or(BROKEN)? as usize;
        let name = directory.get(at + 46..at + 46 + name_len).ok_or(BROKEN)?;
        at += 46 + name_len + extra_len + comment_len;
        if name != wanted.as_bytes() {
            continue;
        }
        if u32_at(archive, local) != Some(LOCAL_HEADER) {
            return Err(BROKEN);
        }
        let data = local
            + 30
            + u16_at(archive, local + 26).ok_or(BROKEN)?
            + u16_at(archive, local + 28).ok_or(BROKEN)?;
        let data = archive.get(data..data + compressed).ok_or(BROKEN)?;
        return match method {
            0 => Ok(data.to_vec()),
            8 => {
                let mut out = Vec::new();
                DeflateDecoder::new(data)
                    .take(MAX_MANIFEST_BYTES)
                    .read_to_end(&mut out)
                    .map_err(|_| BROKEN)?;
                Ok(out)
            }
            _ => Err("the zip archive uses an unsupported compression method"),
        };
    }
    Err("the file has no base/manifest/AndroidManifest.xml, so it is no Android App Bundle")
}

enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

/// The fields of one protobuf message, or `None` if it is cut short.
fn fields(mut bytes: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
    fn read_varint(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let key = read_varint(&mut bytes)?;
        let field = match key & 7 {
            0 => Field::Varint(read_varint(&mut bytes)?),
            2 => {
                let len = usize::try_from(read_varint(&mut bytes)?).ok()?;
                let (value, rest) = bytes.split_at_checked(len)?;
                bytes = rest;
                Field::Bytes(value)
            }
            wire @ (1 | 5) => {
                let len = if wire == 1 { 8 } else { 4 };
                bytes = bytes.split_at_checked(len)?.1;
                Field::Fixed
            }
            _ => return None,
        };
        out.push((key >> 3, field));
    }
    Some(out)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The number in an attribute's compiled item, if it holds one:
/// Item.prim (7), then Primitive.int_decimal_value (6) or
/// int_hexadecimal_value (7).
fn compiled_int(item: &[u8]) -> Option<i64> {
    let item = fields(item)?;
    let primitive = item.iter().find_map(|field| match field {
        (7, Field::Bytes(primitive)) => Some(*primitive),
        _ => None,
    })?;
    fields(primitive)?.iter().find_map(|field| match field {
        (6 | 7, Field::Varint(raw)) => Some(i64::from(*raw as u32 as i32)),
        _ => None,
    })
}

/// Reads the manifest of an uploaded bundle.
pub fn read_manifest(archive: &[u8]) -> Result<Manifest, &'static str> {
    const BROKEN: &str = "the bundle's AndroidManifest.xml could not be read";
    let manifest = zip_entry(archive, MANIFEST_ENTRY)?;
    let node = fields(&manifest).ok_or(BROKEN)?;
    let element = node
        .iter()
        .find_map(|field| match field {
            (1, Field::Bytes(element)) => Some(*element),
            _ => None,
        })
        .ok_or(BROKEN)?;
    let mut name = String::new();
    let mut package = None;
    let mut version_code = None;
    let mut version_name = None;
    for field in fields(element).ok_or(BROKEN)? {
        match field {
            (3, Field::Bytes(value)) => name = text(value),
            (4, Field::Bytes(attribute)) => {
                let mut namespace = String::new();
                let mut attribute_name = String::new();
                let mut value = String::new();
                let mut number = None;
                for field in fields(attribute).ok_or(BROKEN)? {
                    match field {
                        (1, Field::Bytes(raw)) => namespace = text(raw),
                        (2, Field::Bytes(raw)) => attribute_name = text(raw),
                        (3, Field::Bytes(raw)) => value = text(raw),
                        (6, Field::Bytes(item)) => number = compiled_int(item),
                        _ => {}
                    }
                }
                match (namespace.as_str(), attribute_name.as_str()) {
                    ("", "package") => package = Some(value),
                    (ANDROID_NAMESPACE, "versionCode") => {
                        version_code = number.or_else(|| value.trim().parse().ok());
                    }
                    (ANDROID_NAMESPACE, "versionName") => version_name = Some(value),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if name != "manifest" {
        return Err(BROKEN);
    }
    Ok(Manifest {
        package: package
            .filter(|package| !package.is_empty())
            .ok_or("the bundle's manifest has no package")?,
        version_code: version_code.ok_or("the bundle's manifest has no android:versionCode")?,
        version_name: version_name.filter(|name| !name.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tiny_bundle_reads_back() {
        let manifest = read_manifest(&tiny_bundle_named("com.example.app", 4_210_007, "4.2"));
        assert_eq!(
            manifest,
            Ok(Manifest {
                package: "com.example.app".to_string(),
                version_code: 4_210_007,
                version_name: Some("4.2".to_string()),
            })
        );
    }

    #[test]
    fn a_file_that_is_no_bundle_is_told_apart() {
        assert!(read_manifest(b"not a zip").is_err());
        assert!(read_manifest(&zip(&[("classes.dex", b"dex")])).is_err());
    }
}
