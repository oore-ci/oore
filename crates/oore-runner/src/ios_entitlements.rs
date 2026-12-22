//! The entitlements an iOS bundle is signed with.
//!
//! Oore archives without code signing and signs the result itself, so nothing
//! in the archive says which entitlements the app asks for. They come from the
//! project's `CODE_SIGN_ENTITLEMENTS` files. A provisioning profile only lists
//! what an app may ask for, often as a wildcard: signing with its
//! `associated-domains = *` leaves an app that claims no domain, and its
//! universal links stop opening.

use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use serde_json::{Map, Value};

use crate::tart::shell_quote;

pub(crate) type Entitlements = Map<String, Value>;
type BuildSettings = Map<String, Value>;

const APPLICATION_IDENTIFIER: &str = "application-identifier";
const APS_ENVIRONMENT: &str = "aps-environment";
const ICLOUD_ENVIRONMENT: &str = "com.apple.developer.icloud-container-environment";
const ICLOUD_REQUESTS: [&str; 2] = [
    "com.apple.developer.icloud-services",
    "com.apple.developer.icloud-container-identifiers",
];
/// What Xcode adds from the profile whether or not the project asks for it.
const PROFILE_KEYS: [&str; 3] = [
    "com.apple.developer.team-identifier",
    "get-task-allow",
    "beta-reports-active",
];

/// The build settings of every target in the project, as `xcodebuild` resolved
/// them.
pub(crate) struct ProjectSettings {
    targets: Vec<BuildSettings>,
    /// The workspace as the build saw it; a VM build has its own path.
    build_workspace: PathBuf,
    workspace: PathBuf,
}

/// Flutter's configuration for an archive: the build mode, plus the flavor,
/// which is also the scheme's name.
fn archive_configuration(command: &str, scheme: &str) -> String {
    let has_flag = |flag| command.split_whitespace().any(|arg| arg == flag);
    let mode = if has_flag("--debug") {
        "Debug"
    } else if has_flag("--profile") {
        "Profile"
    } else {
        "Release"
    };
    if scheme.is_empty() || scheme == "Runner" {
        mode.to_string()
    } else {
        format!("{mode}-{scheme}")
    }
}

/// Prints the build settings of every target as JSON. `ios_dir` is relative to
/// the workspace the script starts in.
pub(crate) fn settings_script(
    ios_dir: &Path,
    project: &str,
    command: &str,
    scheme: &str,
) -> String {
    format!(
        "cd {} && xcodebuild -project {} -alltargets -configuration {} -showBuildSettings -json",
        shell_quote(&ios_dir.display().to_string()),
        shell_quote(project),
        shell_quote(&archive_configuration(command, scheme)),
    )
}

impl ProjectSettings {
    /// Reads the output of [`settings_script`]. A login shell or `xcodebuild`
    /// may print other lines first.
    pub(crate) fn parse(
        output: &str,
        build_workspace: &Path,
        workspace: &Path,
    ) -> anyhow::Result<Self> {
        let entries = output
            .match_indices('[')
            .filter(|(index, _)| *index == 0 || output.as_bytes()[index - 1] == b'\n')
            .find_map(|(index, _)| {
                serde_json::Deserializer::from_str(&output[index..])
                    .into_iter::<Vec<Value>>()
                    .next()?
                    .ok()
            })
            .context("xcodebuild printed no build settings")?;
        let targets = entries
            .into_iter()
            .filter_map(|mut entry| match entry.get_mut("buildSettings")?.take() {
                Value::Object(settings) => Some(settings),
                _ => None,
            })
            .collect();
        Ok(Self {
            targets,
            build_workspace: build_workspace.to_path_buf(),
            workspace: workspace.to_path_buf(),
        })
    }

    /// The settings of the target that built `bundle_name` (`Runner.app`). A
    /// bundle ID can be rewritten during the build, so the name decides when no
    /// target has the ID.
    pub(crate) fn target(
        &self,
        bundle_id: &str,
        bundle_name: &str,
    ) -> anyhow::Result<&BuildSettings> {
        let find = |key: &str, value: &str| {
            self.targets
                .iter()
                .filter(|settings| {
                    setting(settings, "FULL_PRODUCT_NAME")
                        .is_some_and(|name| name.ends_with(".app") || name.ends_with(".appex"))
                })
                .find(|settings| setting(settings, key) == Some(value))
        };
        find("PRODUCT_BUNDLE_IDENTIFIER", bundle_id)
            .or_else(|| find("FULL_PRODUCT_NAME", bundle_name))
            .with_context(|| {
                format!("no target in the Xcode project builds {bundle_name} ({bundle_id})")
            })
    }

    /// The host's copy of the target's entitlements file; `None` when the
    /// target asks for no capability.
    pub(crate) fn entitlements_file(
        &self,
        settings: &BuildSettings,
    ) -> anyhow::Result<Option<PathBuf>> {
        let Some(file) = setting(settings, "CODE_SIGN_ENTITLEMENTS").filter(|v| !v.is_empty())
        else {
            return Ok(None);
        };
        let root = setting(settings, "SRCROOT").context("the target has no SRCROOT")?;
        let path = Path::new(root).join(file);
        // macOS reports /tmp and /var paths with their /private prefix.
        let relative = [&self.build_workspace, &self.workspace]
            .into_iter()
            .flat_map(|base| [base.clone(), Path::new("/private").join(strip_root(base))])
            .find_map(|base| path.strip_prefix(base).ok().map(Path::to_path_buf))
            .with_context(|| format!("entitlements file {file} is outside the build workspace"))?;
        let host = self.workspace.join(relative);
        let resolved = host
            .canonicalize()
            .with_context(|| format!("the entitlements file {file} does not exist"))?;
        // The repository names this file, so keep it from pointing at the host.
        anyhow::ensure!(
            resolved.starts_with(self.workspace.canonicalize()?),
            "entitlements file {file} is outside the build workspace"
        );
        Ok(Some(resolved))
    }
}

fn strip_root(path: &Path) -> PathBuf {
    path.components()
        .filter(|part| !matches!(part, Component::RootDir))
        .collect()
}

fn setting<'a>(settings: &'a BuildSettings, key: &str) -> Option<&'a str> {
    settings.get(key).and_then(Value::as_str)
}

/// The entitlements to sign `bundle_id` with: what the project requests, plus
/// the identity the profile supplies. Fails, as Xcode does, when the profile
/// doesn't allow a request.
pub(crate) fn signing_entitlements(
    bundle_id: &str,
    requested: Entitlements,
    settings: &BuildSettings,
    profile: &Entitlements,
) -> anyhow::Result<Entitlements> {
    let prefix = profile
        .get(APPLICATION_IDENTIFIER)
        .and_then(Value::as_str)
        .and_then(|id| id.split_once('.'))
        .map(|(prefix, _)| prefix)
        .context("the provisioning profile has no application identifier")?;

    let mut entitlements = Entitlements::new();
    for (key, value) in requested {
        let mut value = expand(value, &|name| match name {
            "AppIdentifierPrefix" | "TeamIdentifierPrefix" => Some(format!("{prefix}.")),
            "CFBundleIdentifier" | "PRODUCT_BUNDLE_IDENTIFIER" => Some(bundle_id.to_string()),
            _ => setting(settings, name).map(str::to_string),
        })
        .with_context(|| format!("could not resolve the entitlement {key}"))?;
        let allowed = profile.get(&key);
        if key == APS_ENVIRONMENT {
            // A development or production app is the profile's choice.
            if let Some(environment) = allowed {
                value = environment.clone();
            }
        }
        // Sandbox and hardened-runtime keys need no profile; app groups do.
        let needs_profile = !key.starts_with("com.apple.security.")
            || key == "com.apple.security.application-groups";
        anyhow::ensure!(
            !needs_profile || allowed.is_some_and(|allowed| allows(allowed, &value)),
            "{bundle_id} asks for the entitlement {key} = {value}, which its provisioning profile doesn't allow. Turn the capability on for this App ID in the Apple Developer portal, then create the profile again and update it in Oore"
        );
        entitlements.insert(key, value);
    }

    if ICLOUD_REQUESTS
        .iter()
        .any(|key| entitlements.contains_key(*key))
        && !entitlements.contains_key(ICLOUD_ENVIRONMENT)
        && profile
            .get(ICLOUD_ENVIRONMENT)
            .is_some_and(|allowed| allows(allowed, &"Production".into()))
    {
        entitlements.insert(ICLOUD_ENVIRONMENT.into(), "Production".into());
    }
    for key in PROFILE_KEYS {
        if let Some(value) = profile.get(key) {
            entitlements.insert(key.into(), value.clone());
        }
    }
    entitlements.insert(
        APPLICATION_IDENTIFIER.into(),
        format!("{prefix}.{bundle_id}").into(),
    );
    Ok(entitlements)
}

/// Whether a profile's value covers a requested one. A profile lists every
/// value it allows, and a trailing `*` allows any ending.
fn allows(profile: &Value, requested: &Value) -> bool {
    match (profile, requested) {
        (_, Value::Array(requested)) => requested.iter().all(|item| allows(profile, item)),
        (Value::Array(allowed), _) => allowed.iter().any(|item| allows(item, requested)),
        (Value::String(allowed), Value::String(requested)) => {
            allowed == requested
                || allowed
                    .strip_suffix('*')
                    .is_some_and(|start| requested.starts_with(start))
        }
        (_, Value::Bool(false)) => true,
        _ => profile == requested,
    }
}

/// Replaces `$(NAME)` and `${NAME}` in every string of an entitlement.
fn expand(value: Value, lookup: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Value> {
    Ok(match value {
        Value::String(text) => Value::String(expand_string(&text, lookup)?),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| expand(item, lookup))
                .collect::<anyhow::Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| Ok((key, expand(item, lookup)?)))
                .collect::<anyhow::Result<_>>()?,
        ),
        other => other,
    })
}

fn expand_string(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<String> {
    let mut expanded = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("$(").into_iter().chain(rest.find("${")).min() {
        let close = if rest[start..].starts_with("$(") {
            ')'
        } else {
            '}'
        };
        let name = rest[start + 2..]
            .split_once(close)
            .map(|(name, _)| name)
            .with_context(|| format!("{text} has an unclosed variable"))?;
        let value = lookup(name)
            .with_context(|| format!("{text} uses the build setting {name}, which is not set"))?;
        expanded.push_str(&rest[..start]);
        expanded.push_str(&value);
        rest = &rest[start + 2 + name.len() + 1..];
    }
    expanded.push_str(rest);
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => panic!("not an object"),
        }
    }

    /// The entitlements of an App Store profile, wildcards included.
    fn app_store_profile() -> Entitlements {
        object(json!({
            "application-identifier": "TEAM123456.com.example.app",
            "com.apple.developer.team-identifier": "TEAM123456",
            "get-task-allow": false,
            "beta-reports-active": true,
            "aps-environment": "production",
            "keychain-access-groups": ["TEAM123456.*", "com.apple.token"],
            "com.apple.developer.associated-domains": "*",
            "com.apple.developer.healthkit": true,
            "com.apple.security.application-groups": ["group.com.example.app"],
        }))
    }

    fn sign(requested: Value) -> anyhow::Result<Value> {
        signing_entitlements(
            "com.example.app",
            object(requested),
            &object(json!({ "LINK_HOST": "links.example.com" })),
            &app_store_profile(),
        )
        .map(Value::Object)
    }

    #[test]
    fn signs_with_the_projects_domains_not_the_profiles_wildcard() {
        let signed = sign(json!({
            "aps-environment": "development",
            "com.apple.developer.associated-domains": ["applinks:example.com", "applinks:$(LINK_HOST)"],
        }))
        .unwrap();
        // HealthKit and the wildcard keychain groups are only allowed by the
        // profile, never requested, so they stay out.
        assert_eq!(
            signed,
            json!({
                "application-identifier": "TEAM123456.com.example.app",
                "com.apple.developer.team-identifier": "TEAM123456",
                "get-task-allow": false,
                "beta-reports-active": true,
                "aps-environment": "production",
                "com.apple.developer.associated-domains": ["applinks:example.com", "applinks:links.example.com"],
            })
        );
    }

    #[test]
    fn resolves_the_team_prefix_in_keychain_groups() {
        let signed = sign(json!({
            "keychain-access-groups": ["$(AppIdentifierPrefix)com.example.shared", "${TeamIdentifierPrefix}$(CFBundleIdentifier)"],
        }))
        .unwrap();
        assert_eq!(
            signed["keychain-access-groups"],
            json!([
                "TEAM123456.com.example.shared",
                "TEAM123456.com.example.app"
            ])
        );
    }

    #[test]
    fn a_wildcard_profile_still_gives_the_app_its_own_identifier() {
        let mut profile = app_store_profile();
        profile.insert("application-identifier".into(), "TEAM123456.*".into());
        let signed = signing_entitlements(
            "com.example.app",
            Entitlements::new(),
            &BuildSettings::new(),
            &profile,
        )
        .unwrap();
        assert_eq!(
            signed["application-identifier"],
            "TEAM123456.com.example.app"
        );
    }

    #[test]
    fn refuses_what_the_profile_does_not_allow() {
        for (requested, key) in [
            (
                json!({ "com.apple.developer.nfc.readersession.formats": ["TAG"] }),
                "nfc",
            ),
            (
                json!({ "com.apple.security.application-groups": ["group.other"] }),
                "group.other",
            ),
            (
                json!({ "keychain-access-groups": ["$(NOPE)shared"] }),
                "keychain-access-groups",
            ),
        ] {
            let error = format!("{:#}", sign(requested).unwrap_err());
            assert!(error.contains(key), "{error}");
        }
    }

    #[test]
    fn picks_the_configuration_flutter_archives() {
        let ipa = "flutter build ipa --release --no-codesign";
        assert_eq!(archive_configuration(ipa, "Runner"), "Release");
        assert_eq!(archive_configuration(ipa, "staging"), "Release-staging");
        assert_eq!(
            archive_configuration("flutter build ipa --profile", "Runner"),
            "Profile"
        );
    }

    #[test]
    fn finds_a_vm_builds_entitlements_file_in_the_host_workspace() {
        let workspace = std::env::temp_dir().join(format!("oore-ent-{}", std::process::id()));
        std::fs::create_dir_all(workspace.join("ios/Runner")).unwrap();
        std::fs::write(workspace.join("ios/Runner/Release.entitlements"), "").unwrap();
        std::fs::write(workspace.with_extension("secret"), "").unwrap();

        let target = |id: &str, name: &str, file: &str| {
            json!({ "action": "build", "target": name, "buildSettings": {
                "PRODUCT_BUNDLE_IDENTIFIER": id,
                "FULL_PRODUCT_NAME": name,
                "SRCROOT": "/Users/admin/work/ios",
                "CODE_SIGN_ENTITLEMENTS": file,
            }})
        };
        let outside = format!(
            "../../{}.secret",
            workspace.file_name().unwrap().to_str().unwrap()
        );
        let output = format!(
            "Welcome to the VM\n{}\n",
            serde_json::to_string_pretty(&json!([
                target(
                    "com.example.app",
                    "Runner.app",
                    "Runner/Release.entitlements"
                ),
                target("com.example.app.widget", "Widget.appex", ""),
                target("com.example.app.bad", "Bad.appex", &outside),
            ]))
            .unwrap()
        );
        let project =
            ProjectSettings::parse(&output, Path::new("/Users/admin/work"), &workspace).unwrap();
        let file = |id: &str, name: &str| {
            project
                .target(id, name)
                .and_then(|settings| project.entitlements_file(settings))
        };

        assert_eq!(
            file("com.example.app", "Runner.app").unwrap(),
            Some(
                workspace
                    .join("ios/Runner/Release.entitlements")
                    .canonicalize()
                    .unwrap()
            )
        );
        assert_eq!(
            file("com.example.renamed", "Runner.app").unwrap(),
            file("com.example.app", "Runner.app").unwrap()
        );
        assert_eq!(
            file("com.example.app.widget", "Widget.appex").unwrap(),
            None
        );
        assert!(file("com.example.app.bad", "Bad.appex").is_err());
        assert!(file("com.example.none", "None.appex").is_err());

        std::fs::remove_file(workspace.with_extension("secret")).unwrap();
        std::fs::remove_dir_all(workspace).unwrap();
    }
}
