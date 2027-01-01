//! Certificates, profiles, devices and bundle IDs:
//! <https://developer.apple.com/documentation/appstoreconnectapi/provisioning>.
//!
//! The reference gives the shapes. Not documented: when Apple answers 409
//! and with which text. The texts here are the ones Apple is seen to send:
//! "You already have a current … certificate or a pending certificate
//! request.", "Multiple profiles found with the name …", "A device with
//! number … already exists on this team." and "An App ID with Identifier …
//! is not available."

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use super::errors::{
    Outcome, attribute_duplicate, attribute_invalid, entity, relationship_invalid,
};
use super::state::State;
use super::store::{Db, date, res};
use super::write::{Done, Entity, must};

const YEAR_SECS: i64 = 365 * 24 * 3600;
/// The team every stand-in resource belongs to.
pub const TEAM_ID: &str = "STANDIN123";

/// Certificate types that sign builds for distribution.
const DISTRIBUTION: [&str; 3] = ["DISTRIBUTION", "IOS_DISTRIBUTION", "MAC_APP_DISTRIBUTION"];

pub fn add_certificate(
    db: &mut Db,
    kind: &str,
    content: &str,
    serial: Option<&str>,
    expires: i64,
) -> String {
    let id = db.short();
    let serial = serial.map_or_else(
        || format!("5741{:012X}", db.all("certificates").len() + 1),
        str::to_string,
    );
    let label = match kind {
        "DISTRIBUTION" => "Apple Distribution",
        "DEVELOPMENT" => "Apple Development",
        "IOS_DISTRIBUTION" => "iOS Distribution",
        "IOS_DEVELOPMENT" => "iOS Development",
        other => other,
    };
    db.insert(
        "certificates",
        res(
            id,
            json!({
                "name": format!("{label}: Stand-In Team"),
                "certificateType": kind,
                "displayName": "Stand-In Team",
                "serialNumber": serial,
                "platform": kind.starts_with("IOS_").then_some("IOS"),
                "expirationDate": date(expires),
                "certificateContent": content,
                "activated": true,
            }),
        ),
    )
}

/// Issues a certificate for a signing request. The team may hold only so
/// many of a distribution type.
pub fn create_certificate(state: &mut State, now: i64, entity: &Entity) -> Outcome<Done> {
    let kind = entity
        .str("certificateType")
        .unwrap_or_default()
        .to_string();
    if entity
        .str("csrContent")
        .is_none_or(|csr| csr.trim().len() < 16)
    {
        return Err(attribute_invalid(
            "csrContent",
            "The attribute 'csrContent' is not a certificate signing request.",
        ));
    }
    let held = state
        .db
        .all("certificates")
        .iter()
        .filter(|certificate| certificate.is("certificateType", &kind))
        .count();
    if DISTRIBUTION.contains(&kind.as_str()) && held >= state.knobs.certificate_limit {
        return Err(entity_conflict(
            "You already have a current Distribution certificate or a pending certificate request.",
        ));
    }
    let content = state
        .knobs
        .issued_certificate_content
        .clone()
        .unwrap_or_else(|| STANDARD.encode(format!("stand-in certificate {}", held + 1)));
    let id = add_certificate(&mut state.db, &kind, &content, None, now + YEAR_SECS);
    Ok(Done::Made("certificates", id))
}

fn entity_conflict(detail: &str) -> super::errors::Problem {
    entity(
        "ENTITY_ERROR",
        "There is a problem with the request entity",
        detail,
    )
}

/// Revokes a certificate. Profiles made with it stop being valid.
pub fn delete_certificate(state: &mut State, id: &str) -> Outcome<Done> {
    let db = &mut state.db;
    db.remove("certificates", id);
    for profile in db.each_mut("profiles") {
        let Some(certificates) = profile.many.get_mut("certificates") else {
            continue;
        };
        if certificates.iter().any(|certificate| certificate == id) {
            certificates.retain(|certificate| certificate != id);
            profile.set("profileState", "INVALID");
        }
    }
    Ok(Done::Gone)
}

pub fn add_profile(
    db: &mut Db,
    attrs: &Map<String, Value>,
    bundle_id: &str,
    certificates: &[String],
    devices: &[String],
    now: i64,
) -> String {
    let id = db.short();
    let uuid = db.uuid();
    let name = attrs
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let identifier = db
        .get("bundleIds", bundle_id)
        .map(|bundle| bundle.text("identifier"))
        .unwrap_or_default();
    // A real profile is this property list inside a signed envelope. The
    // stand-in has no Apple key to sign with, so it sends the list bare.
    let content = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
         <key>Name</key><string>{name}</string>\
         <key>UUID</key><string>{uuid}</string>\
         <key>TeamIdentifier</key><array><string>{TEAM_ID}</string></array>\
         <key>Entitlements</key><dict><key>application-identifier</key><string>{TEAM_ID}.{identifier}</string></dict>\
         </dict></plist>\n"
    );
    let mut profile = res(
        id,
        json!({
            "platform": "IOS",
            "profileState": "ACTIVE",
            "profileContent": STANDARD.encode(content),
            "uuid": uuid,
            "createdDate": date(now),
            "expirationDate": date(now + YEAR_SECS),
        }),
    );
    for (name, value) in attrs {
        profile.set(name, value.clone());
    }
    profile
        .one
        .insert("bundleId".to_string(), bundle_id.to_string());
    profile
        .many
        .insert("certificates".to_string(), certificates.to_vec());
    profile.many.insert("devices".to_string(), devices.to_vec());
    db.insert("profiles", profile)
}

/// Makes a profile from a bundle ID, certificates and, for development and
/// ad hoc profiles, devices.
///
/// Not documented: that a profile's type must fit its certificates and
/// devices. App Store Connect offers only fitting ones when a profile is
/// made by hand.
pub fn create_profile(state: &mut State, now: i64, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let name = entity.str("name").unwrap_or_default();
    let kind = entity.str("profileType").unwrap_or_default();
    let bundle_id = entity.one("bundleId").unwrap_or_default().to_string();
    must(db, "bundleIds", &bundle_id, "bundleId")?;
    let certificates = entity.many.get("certificates").cloned().unwrap_or_default();
    let devices = entity.many.get("devices").cloned().unwrap_or_default();
    let development = kind.ends_with("_DEVELOPMENT");
    for certificate in &certificates {
        let certificate = must(db, "certificates", certificate, "certificates")?;
        let for_development = certificate.text("certificateType").ends_with("DEVELOPMENT");
        if for_development != development {
            return Err(relationship_invalid(
                "certificates",
                format!(
                    "A {} certificate can not be used for a profile of type {kind}.",
                    certificate.text("certificateType")
                ),
            ));
        }
    }
    for device in &devices {
        must(db, "devices", device, "devices")?;
    }
    let with_devices = development || kind.ends_with("_ADHOC");
    if with_devices && devices.is_empty() {
        return Err(relationship_invalid(
            "devices",
            format!("A profile of type {kind} needs at least one device."),
        ));
    }
    if !with_devices && !devices.is_empty() {
        return Err(relationship_invalid(
            "devices",
            format!("A profile of type {kind} can not list devices."),
        ));
    }
    if db
        .find("profiles", |profile| profile.is("name", name))
        .is_some()
    {
        return Err(entity_conflict(&format!(
            "Multiple profiles found with the name '{name}'.  Please remove the duplicate profiles and try again."
        )));
    }
    let id = add_profile(db, &entity.attrs, &bundle_id, &certificates, &devices, now);
    Ok(Done::Made("profiles", id))
}

pub fn delete_profile(state: &mut State, id: &str) -> Outcome<Done> {
    state.db.remove("profiles", id);
    Ok(Done::Gone)
}

/// Whether text is a device identifier: 40 hex digits, or the newer
/// `00008030-001A2B3C4D5E6F70` form.
fn is_udid(udid: &str) -> bool {
    let hex = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    match udid.split_once('-') {
        Some((head, tail)) => head.len() == 8 && tail.len() == 16 && hex(head) && hex(tail),
        None => udid.len() == 40 && hex(udid),
    }
}

pub fn add_device(db: &mut Db, name: &str, udid: &str, platform: &str, now: i64) -> String {
    let id = db.short();
    db.insert(
        "devices",
        res(
            id,
            json!({
                "name": name,
                "udid": udid,
                "platform": platform,
                "deviceClass": "IPHONE",
                "status": "ENABLED",
                "model": null,
                "addedDate": date(now),
            }),
        ),
    )
}

pub fn create_device(state: &mut State, now: i64, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let udid = entity.str("udid").unwrap_or_default();
    if !is_udid(udid) {
        return Err(attribute_invalid(
            "udid",
            format!(
                "The attribute 'udid' has an invalid value: '{udid}' is not a device identifier."
            ),
        ));
    }
    let taken = db.find("devices", |device| {
        device
            .str("udid")
            .is_some_and(|known| known.eq_ignore_ascii_case(udid))
    });
    if taken.is_some() {
        return Err(attribute_invalid(
            "udid",
            format!("A device with number '{udid}' already exists on this team."),
        ));
    }
    let id = add_device(
        db,
        entity.str("name").unwrap_or_default(),
        udid,
        entity.str("platform").unwrap_or("IOS"),
        now,
    );
    Ok(Done::Made("devices", id))
}

pub fn update_device(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let device = state.db.get_mut("devices", id).expect("checked");
    for (name, value) in &entity.attrs {
        device.set(name, value.clone());
    }
    Ok(Done::Changed("devices", id.to_string()))
}

pub fn add_bundle_id(db: &mut Db, identifier: &str, name: &str, platform: &str) -> String {
    let id = db.short();
    db.insert(
        "bundleIds",
        res(
            id,
            json!({
                "identifier": identifier,
                "name": name,
                "platform": platform,
                "seedId": TEAM_ID,
            }),
        ),
    )
}

pub fn create_bundle_id(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let identifier = entity.str("identifier").unwrap_or_default();
    if db
        .find("bundleIds", |bundle| bundle.is("identifier", identifier))
        .is_some()
    {
        return Err(attribute_duplicate(
            "identifier",
            format!(
                "An App ID with Identifier '{identifier}' is not available. Please enter a different string."
            ),
        ));
    }
    let id = add_bundle_id(
        db,
        identifier,
        entity.str("name").unwrap_or_default(),
        entity.str("platform").unwrap_or("IOS"),
    );
    Ok(Done::Made("bundleIds", id))
}

pub fn update_bundle_id(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let bundle = state.db.get_mut("bundleIds", id).expect("checked");
    if let Some(name) = entity.str("name") {
        bundle.set("name", name);
    }
    Ok(Done::Changed("bundleIds", id.to_string()))
}

/// Deletes a bundle ID with its capabilities. Its profiles stop being valid.
pub fn delete_bundle_id(state: &mut State, id: &str) -> Outcome<Done> {
    let db = &mut state.db;
    db.remove("bundleIds", id);
    for capability in db.ids("bundleIdCapabilities", |capability| {
        capability.one("bundleId") == Some(id)
    }) {
        db.remove("bundleIdCapabilities", &capability);
    }
    for profile in db.each_mut("profiles") {
        if profile.one("bundleId") == Some(id) {
            profile.set("profileState", "INVALID");
        }
    }
    Ok(Done::Gone)
}

pub fn create_capability(state: &mut State, entity: &Entity) -> Outcome<Done> {
    let db = &mut state.db;
    let bundle_id = entity.one("bundleId").unwrap_or_default().to_string();
    must(db, "bundleIds", &bundle_id, "bundleId")?;
    let kind = entity.str("capabilityType").unwrap_or_default();
    let taken = db.find("bundleIdCapabilities", |capability| {
        capability.one("bundleId") == Some(bundle_id.as_str())
            && capability.is("capabilityType", kind)
    });
    if taken.is_some() {
        return Err(attribute_duplicate(
            "capabilityType",
            format!("The bundle ID already has the capability {kind}."),
        ));
    }
    let id = db.short();
    let mut made = res(id.clone(), Value::Object(entity.attrs.clone()));
    made.one.insert("bundleId".to_string(), bundle_id);
    db.insert("bundleIdCapabilities", made);
    Ok(Done::Made("bundleIdCapabilities", id))
}

pub fn update_capability(state: &mut State, id: &str, entity: &Entity) -> Outcome<Done> {
    let capability = state
        .db
        .get_mut("bundleIdCapabilities", id)
        .expect("checked");
    for (name, value) in &entity.attrs {
        capability.set(name, value.clone());
    }
    Ok(Done::Changed("bundleIdCapabilities", id.to_string()))
}

pub fn delete_capability(state: &mut State, id: &str) -> Outcome<Done> {
    state.db.remove("bundleIdCapabilities", id);
    Ok(Done::Gone)
}
