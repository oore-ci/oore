//! Signing and store uploads: what the file says, and what a person has to
//! save in Oore first. Keys and passwords never pass through an import.

use std::collections::BTreeSet;

use crate::model::{AppStore, Flow, NoteKind, Notes, Platform, Play};

/// Oore's name for a Google Play track. Google's API calls the closed and
/// open testing tracks `alpha` and `beta`.
pub fn play_track(track: &str) -> String {
    match track.trim() {
        "alpha" => "closed".to_string(),
        "beta" => "open".to_string(),
        "" => "internal".to_string(),
        other => other.to_string(),
    }
}

fn is_flutter(build: &str) -> bool {
    build.contains("flutter build") || build.contains("flutter  build")
}

pub fn set_play(flow: &mut Flow, spec: Play, notes: &mut Notes) {
    let name = flow.name.clone();
    let Some((_, target)) = flow
        .targets
        .iter_mut()
        .find(|(key, _)| *key == Platform::Android)
    else {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "The upload to Google Play is not carried over: no Android build command was found.",
        );
        return;
    };
    let bundles = target.build.contains("appbundle")
        || target.build.contains("bundle")
        || target
            .artifacts
            .iter()
            .any(|pattern| pattern.ends_with(".aab"));
    if !bundles {
        notes.add(
            NoteKind::Check,
            Some(&name),
            "Google Play takes an .aab file, but the Android build makes an .apk. Build a bundle.",
        );
    }
    target.publish.play = Some(spec);
    notes.command(
        NoteKind::Todo,
        None,
        "Connect the app to Google Play with a service account key. The key your old CI used works.",
        "oore store connect google-play --app <app> --key <play.json> --package <package name>",
    );
}

pub fn set_app_store(flow: &mut Flow, spec: AppStore, notes: &mut Notes) {
    let name = flow.name.clone();
    let Some((_, target)) = flow
        .targets
        .iter_mut()
        .find(|(key, _)| *key == Platform::Ios)
    else {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "The upload to App Store Connect is not carried over: no iOS build command was found.",
        );
        return;
    };
    if !is_flutter(&target.build) {
        notes.add(
            NoteKind::Dropped,
            Some(&name),
            "The upload to App Store Connect is not carried over. Oore uploads the iOS builds it signs, and for now it signs Flutter builds only.",
        );
        return;
    }
    target.publish.app_store = Some(spec);
    notes.command(
        NoteKind::Todo,
        None,
        "Connect the app to App Store Connect with an API key.",
        "oore store connect app-store --app <app> --key <AuthKey_XXXX.p8> --issuer-id <issuer id>",
    );
}

/// Settles which signing files each workflow names, after its steps and
/// uploads are known, and says what to save in Oore under those names.
pub fn finish_signing(flow: &mut Flow, left_out: &BTreeSet<Platform>, notes: &mut Notes) {
    let name = flow.name.clone();
    match flow.target(Platform::Android) {
        None => flow.signing_android = None,
        Some(target) => {
            let signed = left_out.contains(&Platform::Android) || target.publish.play.is_some();
            if flow.signing_android.is_none() && signed {
                flow.signing_android = Some("upload-key".to_string());
            }
        }
    }
    if let Some(key) = &flow.signing_android {
        notes.command(
            NoteKind::Todo,
            None,
            format!("Save the Android keystore in Oore as \"{key}\". Use your own copy of the file; Oore then signs every release build with it."),
            format!("oore signing add --app <app> --name {key} --keystore <upload.jks> --alias <alias>"),
        );
    }
    match flow.target(Platform::Ios) {
        None => flow.signing_ios = None,
        Some(target) if !is_flutter(&target.build) => {
            flow.signing_ios = None;
            notes.add(
                NoteKind::Todo,
                Some(&name),
                "The iOS build is not a Flutter build. Oore signs Flutter iOS builds only for now, so this one keeps the signing commands it had. They need the certificate and profile on the runner.",
            );
        }
        Some(target) => {
            let uploads = target.publish.app_store.is_some();
            let unsigned =
                target.build.contains("--no-codesign") || target.build.contains("--simulator");
            if flow.signing_ios.is_none()
                && (uploads || left_out.contains(&Platform::Ios))
                && !unsigned
            {
                flow.signing_ios =
                    Some(if uploads { "app-store" } else { "distribution" }.to_string());
            }
        }
    }
    if let Some(key) = &flow.signing_ios {
        notes.command(
            NoteKind::Todo,
            None,
            format!("Save the iOS certificate and its profiles in Oore as \"{key}\". Oore then signs the build; the steps that set up signing are left out."),
            format!("oore signing add --app <app> --name {key} --p12 <distribution.p12> --profile <App.mobileprovision>"),
        );
    }
    if !left_out.is_empty() {
        notes.add(
            NoteKind::Builtin,
            None,
            "signing setup (keychains, keystore files, key.properties)",
        );
    }
}

/// One thing to do for the secrets the scripts read.
pub fn note_secrets(secrets: &BTreeSet<String>, groups: &BTreeSet<String>, notes: &mut Notes) {
    if secrets.is_empty() {
        return;
    }
    let from = if groups.is_empty() {
        String::new()
    } else {
        format!(
            " Their values are in Codemagic's variable group{} {}.",
            if groups.len() == 1 { "" } else { "s" },
            groups.iter().cloned().collect::<Vec<_>>().join(", ")
        )
    };
    let names: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let (what, command) = match names.as_slice() {
        [one] => (
            format!("the secret {one}"),
            format!("oore secret set {one} --app <app>"),
        ),
        many => (
            format!(
                "these {} secrets, once per name: {}",
                many.len(),
                many.join(", ")
            ),
            "oore secret set <NAME> --app <app>".to_string(),
        ),
    };
    notes.command(
        NoteKind::Todo,
        None,
        format!(
            "Save {what}. The steps read them, and Oore keeps no values from your old CI.{from}"
        ),
        command,
    );
}
