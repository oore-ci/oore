//! iOS signing on the runner, as far as it goes without a Mac: which
//! certificate and profile sign what, what is cleaned up, and what a log shows.

use oore_contract::{IosSigningMode, RunnerIosProvisioningProfile};
use std::os::unix::fs::PermissionsExt;

use super::test_support::TempDir;
use super::*;

fn bundle() -> RunnerIosSigningBundle {
    RunnerIosSigningBundle {
        enabled: true,
        mode: IosSigningMode::Manual,
        team_id: "TEAM123456".to_string(),
        export_method: IosExportMethod::AppStore,
        p12_filename: "dist.p12".to_string(),
        p12_base64: "cDEyLWJ5dGVz".to_string(),
        p12_password: "p12-password".to_string(),
        provisioning_profiles: vec![RunnerIosProvisioningProfile {
            bundle_id: "com.example.kite".to_string(),
            profile_filename: "kite.mobileprovision".to_string(),
            profile_base64: "cHJvZmlsZS1ieXRlcw==".to_string(),
            profile_uuid: Some("1111-2222".to_string()),
            profile_name: Some("Kite".to_string()),
        }],
    }
}

/// Signing prepared with a profile for each of `bundle_ids`, named after it.
fn prepared(bundle_ids: &[&str]) -> IosSigningMaterialization {
    IosSigningMaterialization {
        keychain_path: PathBuf::from("/signing/oore-ci-build.keychain-db"),
        signing_dir: PathBuf::from("/signing"),
        bundle_profile_mapping: bundle_ids
            .iter()
            .map(|id| (id.to_string(), format!("profile of {id}")))
            .collect(),
        bundle_profile_paths: bundle_ids
            .iter()
            .map(|id| (id.to_string(), PathBuf::from(id)))
            .collect(),
        effective_export_method: "app-store-connect".to_string(),
        signing_identity_sha1: "A".repeat(40),
        signing_identity_name: Some("Apple Distribution: Acme (TEAM123456)".to_string()),
    }
}

/// One certificate as `security find-certificate -a -Z` prints it.
fn certificate(name: &str, sha1: &str) -> String {
    format!(
        "SHA-256 hash: {}\nSHA-1 hash: {sha1}\nkeychain: \"/signing/oore-ci-build.keychain-db\"\n\
         version: 512\nclass: 0x80001000 \nattributes:\n    \"alis\"<blob>=\"{name}\"\n    \
         \"cenc\"<uint32>=0x00000003 \n",
        "0".repeat(64)
    )
}

#[test]
fn a_distribution_certificate_signs_and_a_development_one_never_does() {
    let development = certificate("Apple Development: Ada (AAAA)", &"D".repeat(40));
    let authority = certificate("Apple Worldwide Developer Relations", &"E".repeat(40));
    let distribution = certificate("Apple Distribution: Acme (TEAM123456)", &"F".repeat(40));

    // A .p12 may bring more certificates than the one to sign with.
    let all = format!("{development}{authority}{distribution}");
    assert_eq!(
        parse_distribution_certificate(&all),
        Some((
            "F".repeat(40),
            "Apple Distribution: Acme (TEAM123456)".to_string()
        ))
    );
    let older = certificate("iPhone Distribution: Acme (TEAM123456)", &"F".repeat(40));
    assert!(parse_distribution_certificate(&older).is_some());
    let none = format!("{development}{authority}");
    assert_eq!(parse_distribution_certificate(&none), None);
}

#[test]
fn an_extension_is_signed_with_its_own_profile_or_not_at_all() {
    let signing = prepared(&["com.example.kite.widget", "com.example.kite"]);
    for id in ["com.example.kite", "com.example.kite.widget"] {
        assert_eq!(
            profile_path_for_bundle(&signing, id).unwrap(),
            Path::new(id)
        );
    }
    let error = profile_path_for_bundle(&signing, "com.example.kite.watch").unwrap_err();
    assert!(
        error.to_string().contains("com.example.kite.watch"),
        "{error}"
    );
}

#[test]
fn what_an_app_holds_is_signed_before_the_app() {
    let dir = TempDir::new("oore-ios-nested");
    for path in [
        "Kite.app/Info.plist",
        "Kite.app/PlugIns/Widget.appex/Info.plist",
        "Kite.app/Watch/Watch.app/Info.plist",
        "Kite.app/Watch/Watch.app/PlugIns/Face.appex/Info.plist",
    ] {
        dir.write(path, "");
    }
    let bundles = collect_provisioned_bundles_deepest_first(&dir.join("Kite.app")).unwrap();
    // Changing what a signed bundle holds breaks its signature.
    let place = |name: &str| {
        bundles
            .iter()
            .position(|path| path.ends_with(name))
            .unwrap()
    };
    assert_eq!(bundles.len(), 4, "{bundles:?}");
    assert!(place("Face.appex") < place("Watch.app"));
    assert!(place("Watch.app") < place("Kite.app"));
    assert!(place("Widget.appex") < place("Kite.app"));
}

#[test]
fn a_failed_signing_tool_says_why_and_not_with_which_password() {
    let dir = TempDir::new("oore-ios-tool");
    let tool = dir.join("security");
    let run = |body: &str| {
        super::test_support::write_script(&tool, body);
        let args = ["import", "dist.p12", "-P", "p12-password"];
        let error = run_ios_signing_tool(tool.to_str().unwrap(), args, "import the certificate");
        format!("{:#}", error.unwrap_err())
    };

    let error = run("#!/bin/sh\necho 'MAC verification failed' >&2\nexit 1\n");
    assert!(error.contains("import the certificate"), "{error}");
    assert!(error.contains("MAC verification failed"), "{error}");
    assert!(!error.contains("p12-password"), "{error}");

    // Some tools explain themselves on stdout.
    let error = run("#!/bin/sh\necho 'errSecInternalComponent'\nexit 1\n");
    assert!(
        error.contains("Re-import the signing credential"),
        "{error}"
    );
}

#[test]
fn the_log_names_the_certificate_and_profiles_and_no_secret() {
    let bundle = bundle();
    let line = ios_signing_prepared_marker(
        "pipeline_profile",
        &bundle,
        &prepared(&["com.example.kite"]),
    );
    for shown in [
        "Apple Distribution: Acme (TEAM123456)",
        "com.example.kite",
        "app-store-connect",
    ] {
        assert!(line.contains(shown), "{line}");
    }
    for secret in [
        &bundle.p12_password,
        &bundle.p12_base64,
        &bundle.provisioning_profiles[0].profile_base64,
    ] {
        assert!(!line.contains(secret.as_str()), "{line}");
    }
}

fn journal(keychain_path: PathBuf) -> IosCleanupJournal {
    IosCleanupJournal {
        keychain_path,
        original_default_keychain: None,
        original_keychains: Vec::new(),
    }
}

#[test]
fn a_keychain_that_cannot_be_removed_is_not_forgotten() {
    let dir = TempDir::new("oore-ios-cleanup");
    let journal_path = dir.join("cleanup-journal.json");
    // Nothing in a folder without write permission can be deleted.
    let signing_dir = dir.join("signing");
    fs::create_dir(&signing_dir).unwrap();
    let keychain = signing_dir.join("oore-ci-build.keychain-db");
    fs::write(&keychain, "not a keychain").unwrap();
    let permit =
        |mode| fs::set_permissions(&signing_dir, fs::Permissions::from_mode(mode)).unwrap();
    permit(0o500);
    let journal = journal(keychain.clone());
    write_ios_cleanup_journal(&journal_path, &journal).unwrap();
    let lock_path = dir.join("lock");
    let mut cleanup = IosSigningCleanup {
        journal_path: Some(journal_path.clone()),
        journal,
        lock: Some(IosSigningLock::acquire_at(&lock_path).unwrap()),
    };
    let next_build = fs::File::open(&lock_path).unwrap();

    cleanup.cleanup().unwrap_err();
    assert!(journal_path.exists());
    std::assert_matches!(next_build.try_lock(), Err(fs::TryLockError::WouldBlock));

    permit(0o700);
    let _ = fs::remove_file(&keychain);
    cleanup.cleanup().unwrap();
    assert!(!journal_path.exists());
    next_build.try_lock().unwrap();
}

/// A workspace that a runner left behind, with a journal about `keychain`.
fn left_behind(root: &TempDir, keychain: impl FnOnce(&Path) -> PathBuf) -> PathBuf {
    let workspace = create_private_workspace_in(root.path(), "r1").unwrap();
    let signing_dir = workspace.join(IOS_SIGNING_DIR);
    fs::create_dir_all(&signing_dir).unwrap();
    let journal = journal(keychain(&signing_dir));
    write_ios_cleanup_journal(&workspace.join(IOS_CLEANUP_JOURNAL), &journal).unwrap();
    fs::write(signing_marker(&workspace).unwrap(), "").unwrap();
    workspace
}

#[test]
fn a_workspace_left_by_a_stopped_runner_goes_once_its_keychain_is_gone() {
    let root = TempDir::new("oore-ios-left-behind");
    let workspace = left_behind(&root, |dir| dir.join("oore-ci-build.keychain-db"));

    let failed = reconcile_stale_workspaces_with(root.path(), |_, _| anyhow::bail!("locked"));
    failed.unwrap_err();
    assert!(workspace.join(IOS_CLEANUP_JOURNAL).exists());

    let mut cleaned = Vec::new();
    reconcile_stale_workspaces_with(root.path(), |workspace, journal| {
        validate_ios_cleanup_journal(workspace, journal)?;
        cleaned.push(journal.keychain_path.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        cleaned,
        [workspace
            .join(IOS_SIGNING_DIR)
            .join("oore-ci-build.keychain-db")]
    );
    assert!(!workspace.exists());
}

#[test]
fn cleaning_up_after_a_stopped_runner_leaves_other_keychains_alone() {
    let root = TempDir::new("oore-ios-other-keychain");
    let login = root.write("login.keychain-db", "the account's own");
    left_behind(&root, |_| login.clone());

    reconcile_stale_workspaces_with(root.path(), |_, journal| cleanup_ios_signing_state(journal))
        .unwrap();
    assert_eq!(fs::read(&login).unwrap(), b"the account's own");
}
