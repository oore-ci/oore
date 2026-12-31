use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path as FsPath, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, PoisonError};
use std::time::SystemTime;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use base64::Engine as _;
use chrono::{DateTime, NaiveDateTime, Utc};
use oore_contract::{
    IosExportMethod, IosSigningMode, RunnerIosProvisioningProfile, RunnerIosSigningBundle,
    RunnerIosSigningResponse,
};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::app_store_connect_keys;
use crate::apple_api::{self, AppleApiCredentials};
use crate::crypto::{self, decrypt_opt, encrypt_opt};
use crate::runners::{RunnerAuth, require_active_job_signing_grant};
use crate::util::{
    ApiFailure, ApiResult, bad_gateway, bad_request, conflict, internal_err, log_internal_err,
    map_store_error, now_unix,
};

pub const MAX_IOS_SIGNING_REQUEST_BYTES: usize = 10 * 1024 * 1024;
const MAX_PROFILE_BYTES: usize = 2 * 1024 * 1024;
#[derive(Debug, Clone, Default, FromRow)]
struct IosSigningSettingsRow {
    id: String,
    enabled: i32,
    mode: String,
    team_id: Option<String>,
    export_method: String,
    bundle_ids_json: String,
    p12_filename: Option<String>,
    p12_encrypted: Option<String>,
    p12_password_encrypted: Option<String>,
    api_key_id: Option<String>,
    api_issuer_id: Option<String>,
    api_private_key_encrypted: Option<String>,
    shared_api_key_id: Option<String>,
    identity_id: Option<String>,
}

#[derive(Debug, Clone, FromRow)]
struct IosProvisioningProfileRow {
    bundle_id: String,
    profile_filename: Option<String>,
    profile_encrypted: Option<String>,
    profile_uuid: Option<String>,
    profile_name: Option<String>,
    expires_at: Option<i64>,
}

#[derive(Debug, Clone, FromRow)]
struct IosDeviceRow {
    id: String,
    udid: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedProvisioningProfile {
    pub bundle_id: String,
    pub profile_uuid: Option<String>,
    pub profile_name: Option<String>,
    pub team_id: Option<String>,
    pub expires_at: Option<i64>,
    pub distribution: ProfileDistribution,
}

/// The parts of a provisioning profile's plist that Oore reads.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ProfilePlist {
    #[serde(rename = "UUID")]
    uuid: Option<String>,
    name: Option<String>,
    #[serde(default)]
    team_identifier: Vec<String>,
    expiration_date: Option<plist::Date>,
    #[serde(default)]
    entitlements: ProfileEntitlements,
    provisioned_devices: Option<Vec<String>>,
    #[serde(default)]
    provisions_all_devices: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct ProfileEntitlements {
    application_identifier: Option<String>,
    get_task_allow: bool,
}

impl ParsedProvisioningProfile {
    fn from_plist(bytes: &[u8]) -> anyhow::Result<Self> {
        let profile: ProfilePlist = plist::from_bytes(bytes)
            .map_err(|e| anyhow::anyhow!("failed to parse provisioning profile plist: {e}"))?;
        let distribution = ProfileDistribution::from_plist(&profile);
        let team_id = profile.team_identifier.into_iter().next();
        let bundle_id = profile
            .entitlements
            .application_identifier
            .and_then(|value| parse_bundle_from_application_identifier(&value, team_id.as_deref()))
            .ok_or_else(|| {
                anyhow::anyhow!("failed to derive bundle identifier from provisioning profile")
            })?;
        Ok(Self {
            bundle_id,
            profile_uuid: profile.uuid,
            profile_name: profile.name,
            team_id,
            expires_at: profile
                .expiration_date
                .map(|date| DateTime::<Utc>::from(SystemTime::from(date)).timestamp()),
            distribution,
        })
    }
}

/// Distribution type read from a provisioning profile's plist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileDistribution {
    Development,
    AdHoc,
    AppStore,
    Enterprise,
}

impl ProfileDistribution {
    fn from_plist(plist: &ProfilePlist) -> Self {
        if plist.provisions_all_devices {
            Self::Enterprise
        } else if plist.provisioned_devices.is_none() {
            Self::AppStore
        } else if plist.entitlements.get_task_allow {
            Self::Development
        } else {
            Self::AdHoc
        }
    }

    /// `None` for development and enterprise profiles, which the credential
    /// library does not sign with.
    pub fn export_method(self) -> Option<IosExportMethod> {
        match self {
            Self::AdHoc => Some(IosExportMethod::AdHoc),
            Self::AppStore => Some(IosExportMethod::AppStore),
            Self::Development | Self::Enterprise => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::AdHoc => "ad hoc",
            Self::AppStore => "App Store",
            Self::Enterprise => "enterprise",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ParsedP12Metadata {
    fingerprint: Option<String>,
    expires_at: Option<i64>,
    serial_number: Option<String>,
}

#[derive(Debug, Clone)]
struct GeneratedApiCertificateBundle {
    certificate_id: String,
    p12_base64: String,
    p12_password: String,
    metadata: ParsedP12Metadata,
}

type GeneratedIosProfile = (
    String,
    Vec<u8>,
    Option<ParsedProvisioningProfile>,
    apple_api::AppleProfile,
);

struct SigningScratch {
    dir: PathBuf,
    keychain: Option<PathBuf>,
}

impl SigningScratch {
    fn new() -> anyhow::Result<Self> {
        let dir = std::env::temp_dir().join(format!("oore-ios-signing-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self {
            dir,
            keychain: None,
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>, label: &str) -> anyhow::Result<PathBuf> {
        let path = self.path(name);
        fs::write(&path, data)
            .map_err(|e| anyhow::anyhow!("failed to write {label} '{}': {e}", path.display()))?;
        Ok(path)
    }

    fn write_secret(
        &self,
        name: &str,
        data: impl AsRef<[u8]>,
        label: &str,
    ) -> anyhow::Result<PathBuf> {
        let path = self.write(name, data, label)?;
        set_strict_permissions(&path);
        Ok(path)
    }
}

impl Drop for SigningScratch {
    fn drop(&mut self) {
        if let Some(path) = self.keychain.take() {
            let path = path.to_string_lossy().into_owned();
            let _ = Command::new("security")
                .args(["delete-keychain", path.as_str()])
                .output();
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn mode_str(mode: IosSigningMode) -> &'static str {
    match mode {
        IosSigningMode::Manual => "manual",
        IosSigningMode::Api => "api",
        IosSigningMode::Hybrid => "hybrid",
    }
}

fn parse_mode(raw: &str) -> IosSigningMode {
    match raw {
        "api" => IosSigningMode::Api,
        "hybrid" => IosSigningMode::Hybrid,
        _ => IosSigningMode::Manual,
    }
}

fn parse_bundle_ids(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

fn encode_bundle_ids(bundle_ids: &[String]) -> String {
    serde_json::to_string(bundle_ids).unwrap_or_else(|_| "[]".to_string())
}

fn decode_b64(value: &str) -> anyhow::Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(value))
        .map_err(|e| anyhow::anyhow!("invalid base64 payload: {e}"))
}

fn encode_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn encrypt_secret(
    value: &str,
    encryption_key: &[u8],
    message: &'static str,
) -> Result<Option<String>, ApiFailure> {
    encrypt_opt(Some(value), encryption_key).map_err(log_internal_err("encryption_error", message))
}

fn decrypt_secret(
    value: Option<&str>,
    encryption_key: &[u8],
    message: &'static str,
) -> Result<Option<String>, ApiFailure> {
    decrypt_opt(value, encryption_key).map_err(log_internal_err("decryption_error", message))
}

fn parse_rfc3339_ts(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        // App Store Connect writes "2027-05-01T15:18:38.000+0000".
        .or_else(|_| DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f%z"))
        .ok()
        .map(|dt| dt.with_timezone(&Utc).timestamp())
}

fn parse_bundle_from_application_identifier(value: &str, team_id: Option<&str>) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(team) = team_id
        && let Some(rest) = trimmed.strip_prefix(&format!("{team}."))
    {
        return Some(rest.to_string());
    }
    trimmed.split_once('.').map(|(_, rest)| rest.to_string())
}

pub(crate) async fn parse_provisioning_profile(
    profile_bytes: Vec<u8>,
) -> anyhow::Result<ParsedProvisioningProfile> {
    tokio::task::spawn_blocking(move || {
        let scratch = SigningScratch::new()?;
        let temp_path = scratch.write(
            "profile.mobileprovision",
            &profile_bytes,
            "temporary provisioning profile",
        )?;

        // `security` is only on a Mac. OpenSSL reads the same signed message;
        // neither checks who signed it.
        let (tool, arguments): (&str, &[&str]) = if cfg!(target_os = "macos") {
            ("security", &["cms", "-D", "-i"])
        } else {
            let verify = &["cms", "-verify", "-noverify", "-inform", "DER", "-in"];
            ("openssl", verify)
        };
        let cms_output = Command::new(tool)
            .args(arguments)
            .arg(&temp_path)
            .output()
            .map_err(|e| anyhow::anyhow!("failed to execute {tool} cms: {e}"))?;
        if !cms_output.status.success() {
            let stderr = String::from_utf8_lossy(&cms_output.stderr);
            anyhow::bail!("failed to decode provisioning profile ({tool} cms): {stderr}");
        }

        ParsedProvisioningProfile::from_plist(&cms_output.stdout)
    })
    .await
    .map_err(|e| anyhow::anyhow!("parse_provisioning_profile task panicked: {e}"))?
}

/// The certificate's expiry, checking the password opens it.
pub(crate) async fn inspect_p12(
    p12_bytes: Vec<u8>,
    password: String,
) -> anyhow::Result<Option<i64>> {
    Ok(parse_p12_metadata(p12_bytes, password).await?.expires_at)
}

fn set_strict_permissions(path: &FsPath) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

fn random_secret_hex() -> String {
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn normalize_serial(value: &str) -> String {
    let filtered: String = value
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    let trimmed = filtered.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

fn find_matching_cert_id(records: &[apple_api::AppleCertificate], serial: &str) -> Option<String> {
    records
        .iter()
        .find(|record| {
            record
                .attributes
                .serial_number
                .as_deref()
                .map(normalize_serial)
                .as_deref()
                == Some(serial)
        })
        .map(|record| record.id.clone())
}

fn parse_openssl_time(value: &str) -> Option<i64> {
    let raw = value.trim();
    if raw.is_empty() {
        return None;
    }
    let utc_value = raw
        .strip_suffix(" GMT")
        .or_else(|| raw.strip_suffix(" UTC"))
        .unwrap_or(raw);
    NaiveDateTime::parse_from_str(utc_value, "%b %e %H:%M:%S %Y")
        .ok()
        .map(|dt| DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).timestamp())
}

/// Reads PKCS#12 data across both macOS LibreSSL and OpenSSL 3.
///
/// OpenSSL 3 needs `-legacy` for older 3DES/SHA1 bundles, while LibreSSL does
/// not recognize that option. Try the portable command first and only retry
/// with OpenSSL 3's compatibility provider when the bundle requires it.
fn run_openssl_pkcs12(args: &[&str]) -> std::io::Result<Output> {
    let primary = Command::new("openssl").arg("pkcs12").args(args).output()?;
    if primary.status.success() {
        return Ok(primary);
    }

    let legacy = Command::new("openssl")
        .args(["pkcs12", "-legacy"])
        .args(args)
        .output()?;

    let legacy_stderr = String::from_utf8_lossy(&legacy.stderr);
    if legacy.status.success()
        || !(legacy_stderr.contains("unknown option") && legacy_stderr.contains("-legacy"))
    {
        Ok(legacy)
    } else {
        Ok(primary)
    }
}

fn run_openssl_ok(args: &[&str], exec_ctx: &str, fail_ctx: &str) -> anyhow::Result<Vec<u8>> {
    let out = Command::new("openssl")
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("{exec_ctx}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("{fail_ctx}: {stderr}");
    }
    Ok(out.stdout)
}

fn extract_p12_parts(
    scratch: &SigningScratch,
    p12_bytes: &[u8],
    p12_password: &str,
    clcerts_only: bool,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let p12_path = scratch.write_secret("input.p12", p12_bytes, "temporary p12 bundle")?;
    let pass_path = scratch.write_secret("pass.txt", p12_password, "temporary p12 password")?;
    let p12_arg = p12_path.to_string_lossy();
    let passin = format!("file:{}", pass_path.display());

    let mut cert_args = vec!["-in", p12_arg.as_ref()];
    if clcerts_only {
        cert_args.push("-clcerts");
    }
    cert_args.extend(["-nokeys", "-passin", &passin]);
    let cert_out = run_openssl_pkcs12(&cert_args)
        .map_err(|e| anyhow::anyhow!("failed to execute openssl pkcs12: {e}"))?;
    if !cert_out.status.success() {
        let stderr = String::from_utf8_lossy(&cert_out.stderr);
        anyhow::bail!("failed to parse p12 certificate with openssl: {stderr}");
    }
    let cert_path = scratch.write_secret("cert.pem", &cert_out.stdout, "temporary certificate")?;

    let key_out = run_openssl_pkcs12(&[
        "-in",
        p12_arg.as_ref(),
        "-nocerts",
        "-nodes",
        "-passin",
        &passin,
    ])
    .map_err(|e| anyhow::anyhow!("failed to execute openssl pkcs12: {e}"))?;
    if !key_out.status.success() {
        let stderr = String::from_utf8_lossy(&key_out.stderr);
        anyhow::bail!("failed to parse p12 private key with openssl: {stderr}");
    }
    let key_path = scratch.write_secret("key.pem", &key_out.stdout, "temporary private key")?;

    Ok((cert_path, key_path))
}

fn export_legacy_p12_blocking(
    scratch: &SigningScratch,
    key_path: &FsPath,
    cert_path: &FsPath,
) -> anyhow::Result<(Vec<u8>, String)> {
    let password = random_secret_hex();
    let pass_path = scratch.write_secret("export-pass.txt", &password, "temporary p12 password")?;
    let out_path = scratch.path("export.p12");
    let passout = format!("file:{}", pass_path.display());

    // Force legacy PKCS#12 encoding that macOS security import
    // (SecKeychainItemImport) actually supports.
    run_openssl_ok(
        &[
            "pkcs12",
            "-export",
            "-certpbe",
            "PBE-SHA1-3DES",
            "-keypbe",
            "PBE-SHA1-3DES",
            "-macalg",
            "SHA1",
            "-inkey",
            key_path.to_string_lossy().as_ref(),
            "-in",
            cert_path.to_string_lossy().as_ref(),
            "-name",
            "Oore CI iOS Distribution",
            "-out",
            out_path.to_string_lossy().as_ref(),
            "-passout",
            &passout,
        ],
        "failed to execute openssl pkcs12 export",
        "failed to export p12 with legacy encoding",
    )?;
    let bytes =
        fs::read(&out_path).map_err(|e| anyhow::anyhow!("failed to read exported p12: {e}"))?;
    Ok((bytes, password))
}

async fn parse_p12_metadata(
    p12_bytes: Vec<u8>,
    p12_password: String,
) -> anyhow::Result<ParsedP12Metadata> {
    tokio::task::spawn_blocking(move || {
        let scratch = SigningScratch::new()?;
        let (cert_path, key_path) = extract_p12_parts(&scratch, &p12_bytes, &p12_password, true)?;
        let cert_arg = cert_path.to_string_lossy();
        let key_arg = key_path.to_string_lossy();

        let cert_pub = run_openssl_ok(
            &["x509", "-in", &cert_arg, "-pubkey", "-noout"],
            "failed to inspect p12 certificate public key",
            "failed to compare p12 certificate public key",
        )?;
        let key_pub = run_openssl_ok(
            &["pkey", "-in", &key_arg, "-pubout"],
            "failed to inspect p12 private key",
            "failed to compare p12 private key",
        )?;
        if cert_pub != key_pub {
            anyhow::bail!("p12 certificate does not match its private key");
        }

        let meta_stdout = run_openssl_ok(
            &[
                "x509",
                "-in",
                &cert_arg,
                "-noout",
                "-fingerprint",
                "-sha256",
                "-enddate",
                "-serial",
            ],
            "failed to execute openssl x509",
            "failed to inspect p12 certificate metadata",
        )?;

        let stdout = String::from_utf8_lossy(&meta_stdout);
        let mut metadata = ParsedP12Metadata::default();
        for line in stdout.lines().map(str::trim) {
            if let Some((_, value)) = line.split_once("Fingerprint=") {
                metadata.fingerprint = Some(value.replace(':', "").to_uppercase());
            } else if let Some(value) = line.strip_prefix("notAfter=") {
                metadata.expires_at = parse_openssl_time(value);
            } else if let Some(value) = line.strip_prefix("serial=") {
                metadata.serial_number = Some(normalize_serial(value));
            }
        }
        Ok(metadata)
    })
    .await
    .map_err(|e| anyhow::anyhow!("parse_p12_metadata task panicked: {e}"))?
}

/// When the last distribution certificate of the p12 ends. One exported after
/// a renewal can hold the old certificate next to the new one, and Apple's own
/// certificates too, which the runner tells apart by name as well.
async fn last_certificate_end(
    p12_bytes: Vec<u8>,
    p12_password: String,
) -> anyhow::Result<Option<i64>> {
    tokio::task::spawn_blocking(move || {
        const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
        let scratch = SigningScratch::new()?;
        let (cert_path, _) = extract_p12_parts(&scratch, &p12_bytes, &p12_password, false)?;
        let certificates = fs::read_to_string(cert_path)?;
        let mut last = None;
        for certificate in certificates.split(BEGIN).skip(1) {
            let path = scratch.write_secret(
                "one.pem",
                format!("{BEGIN}{certificate}"),
                "temporary certificate",
            )?;
            let output = run_openssl_ok(
                &[
                    "x509",
                    "-in",
                    &path.to_string_lossy(),
                    "-noout",
                    "-subject",
                    "-enddate",
                ],
                "failed to execute openssl x509",
                "failed to inspect p12 certificate end",
            )?;
            let output = String::from_utf8_lossy(&output);
            let line = |name: &str| output.lines().find_map(|line| line.strip_prefix(name));
            if !line("subject=").is_some_and(|subject| subject.contains("Distribution")) {
                continue;
            }
            let end = line("notAfter=")
                .and_then(parse_openssl_time)
                .ok_or_else(|| anyhow::anyhow!("the p12 certificate names no end"))?;
            last = last.max(Some(end));
        }
        Ok(last)
    })
    .await?
}

/// Imports the p12 into a scratch keychain and checks that it yields a signing
/// identity. The keychain calls run in-process so neither the p12 password nor
/// the keychain password ever appears on a process command line.
async fn verify_p12_keychain_import_compatibility(
    p12_bytes: Vec<u8>,
    p12_password: String,
) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || {
        let mut scratch = SigningScratch::new()?;
        let keychain_path = scratch.path(&format!("import-check-{}.keychain-db", Uuid::new_v4()));
        scratch.keychain = Some(keychain_path.clone());
        import_p12_into_scratch_keychain(&keychain_path, &p12_bytes, &p12_password)
    })
    .await
    .map_err(|e| anyhow::anyhow!("verify_p12_keychain_import_compatibility task panicked: {e}"))?
}

#[cfg(target_os = "macos")]
fn import_p12_into_scratch_keychain(
    keychain_path: &FsPath,
    p12_bytes: &[u8],
    p12_password: &str,
) -> anyhow::Result<()> {
    use security_framework::import_export::Pkcs12ImportOptions;
    use security_framework::os::macos::keychain::CreateOptions;

    let keychain_password = random_secret_hex();
    let mut keychain = CreateOptions::new()
        .password(&keychain_password)
        .create(keychain_path)
        .map_err(|e| {
            anyhow::anyhow!("failed to create temporary keychain for iOS signing validation: {e}")
        })?;
    keychain.unlock(Some(&keychain_password)).map_err(|e| {
        anyhow::anyhow!("failed to unlock temporary keychain for iOS signing validation: {e}")
    })?;

    let imported = Pkcs12ImportOptions::new()
        .passphrase(p12_password)
        .keychain(keychain)
        .import(p12_bytes)
        .map_err(|e| anyhow::anyhow!("failed to import p12 into macOS keychain: {e}"))?;
    if !imported.iter().any(|item| item.identity.is_some()) {
        anyhow::bail!("p12 imported without a usable macOS signing identity");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn import_p12_into_scratch_keychain(
    keychain_path: &FsPath,
    p12_bytes: &[u8],
    p12_password: &str,
) -> anyhow::Result<()> {
    // Without a keychain to try, the encoding decides: a Mac imports
    // SHA1/3DES bundles and refuses what OpenSSL 3 writes by default.
    let directory = keychain_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("the scratch keychain has no directory"))?;
    let p12_path = directory.join("import-check.p12");
    let pass_path = directory.join("import-check-pass.txt");
    for (path, contents) in [
        (&p12_path, p12_bytes),
        (&pass_path, p12_password.as_bytes()),
    ] {
        fs::write(path, contents)?;
        set_strict_permissions(path);
    }
    let passin = format!("file:{}", pass_path.display());
    let info = run_openssl_pkcs12(&[
        "-in",
        p12_path.to_string_lossy().as_ref(),
        "-info",
        "-noout",
        "-passin",
        &passin,
    ])?;
    let says = String::from_utf8_lossy(&info.stderr).to_ascii_lowercase();
    anyhow::ensure!(info.status.success(), "failed to open the p12: {says}");
    anyhow::ensure!(
        says.contains("mac: sha1") && !says.contains("pbes2"),
        "the p12 is encoded in a way a Mac does not import"
    );
    Ok(())
}

/// Re-export a p12 bundle using legacy 3DES+SHA1 encoding that macOS `security import` supports.
/// Takes the existing p12 bytes and password, extracts key+cert via openssl, then re-exports
/// with `-certpbe PBE-SHA1-3DES -keypbe PBE-SHA1-3DES -macalg SHA1`.
/// Returns `(new_p12_bytes, new_password)` on success.
async fn reexport_p12_legacy(
    p12_bytes: Vec<u8>,
    p12_password: String,
) -> anyhow::Result<(Vec<u8>, String)> {
    tokio::task::spawn_blocking(move || {
        let scratch = SigningScratch::new()?;
        let (cert_path, key_path) = extract_p12_parts(&scratch, &p12_bytes, &p12_password, false)?;
        export_legacy_p12_blocking(&scratch, &key_path, &cert_path)
    })
    .await
    .map_err(|e| anyhow::anyhow!("reexport_p12_legacy task panicked: {e}"))?
}

fn generate_profile_filename(bundle_id: &str, profile_uuid: Option<&str>) -> String {
    if let Some(uuid) = profile_uuid.filter(|uuid| !uuid.trim().is_empty()) {
        return format!("{uuid}.mobileprovision");
    }
    format!("{bundle_id}.mobileprovision")
}

fn profile_name_for_bundle(bundle_id: &str, export_method: IosExportMethod) -> String {
    let mut compact = bundle_id.replace(|ch: char| !ch.is_ascii_alphanumeric(), "-");
    compact.truncate(32);
    let digest = hex::encode(Sha256::digest(bundle_id.as_bytes()));
    let kind = match export_method {
        IosExportMethod::AdHoc => "adhoc",
        IosExportMethod::AppStore => "appstore",
    };
    format!("oore-{kind}-{compact}-{}", &digest[..32])
}

async fn generate_api_certificate_bundle(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
) -> Result<GeneratedApiCertificateBundle, ApiFailure> {
    let scratch = Arc::new(SigningScratch::new().map_err(log_internal_err(
        "ios_signing_error",
        "Failed to prepare iOS certificate generation",
    ))?);
    let key_path = scratch.path("key.pem");
    let csr_path = scratch.path("csr.pem");

    let csr_content = {
        let key_path = key_path.clone();
        let csr_path = csr_path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
            run_openssl_ok(
                &[
                    "genrsa",
                    "-out",
                    key_path.to_string_lossy().as_ref(),
                    "2048",
                ],
                "failed to execute openssl genrsa",
                "Failed to generate iOS private key",
            )?;
            set_strict_permissions(&key_path);
            run_openssl_ok(
                &[
                    "req",
                    "-new",
                    "-key",
                    key_path.to_string_lossy().as_ref(),
                    "-subj",
                    "/CN=Oore CI iOS Distribution",
                    "-out",
                    csr_path.to_string_lossy().as_ref(),
                ],
                "failed to execute openssl req",
                "Failed to generate iOS certificate signing request",
            )?;
            fs::read_to_string(&csr_path)
                .map_err(|e| anyhow::anyhow!("failed to read generated iOS CSR: {e}"))
        })
        .await
        .map_err(log_internal_err(
            "ios_signing_error",
            "Failed to generate iOS certificate key material",
        ))?
        .map_err(|e| {
            error!(error = %e, "failed to generate iOS certificate key material");
            internal_err("ios_signing_error", e.to_string())
        })?
    };

    let created_cert =
        apple_api::create_distribution_certificate(client, creds, &csr_content).await?;
    let certificate_id = created_cert.id.clone();
    match bundle_api_certificate(scratch, key_path, created_cert).await {
        Ok(bundle) => Ok(bundle),
        Err(failure) => {
            revoke_unusable_certificate(client, creds, &certificate_id).await;
            Err(failure)
        }
    }
}

/// The private key of a certificate Oore could not keep is gone, so nobody can
/// use the certificate. Revoke it rather than leave it on the team's limit.
async fn revoke_unusable_certificate(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
    certificate_id: &str,
) {
    match apple_api::revoke_certificate(client, creds, certificate_id).await {
        Ok(()) => warn!(%certificate_id, "revoked an Apple certificate Oore could not keep"),
        Err((_, Json(failure))) => error!(
            %certificate_id,
            error = %failure.error,
            "could not revoke an Apple certificate Oore could not keep; revoke it in the Apple Developer portal"
        ),
    }
}

/// Export the certificate Apple made with its private key, in a form macOS
/// keychains import.
async fn bundle_api_certificate(
    scratch: Arc<SigningScratch>,
    key_path: PathBuf,
    created_cert: apple_api::AppleCertificate,
) -> Result<GeneratedApiCertificateBundle, ApiFailure> {
    let cert_content = created_cert
        .attributes
        .certificate_content
        .as_deref()
        .ok_or_else(|| {
            bad_gateway(
                "apple_api_error",
                "Apple returned certificate without certificate content",
            )
        })?;
    let cert_der = decode_b64(cert_content).map_err(|e| {
        error!(error = %e, "failed to decode Apple certificate content");
        bad_gateway(
            "apple_api_error",
            "Apple returned invalid certificate content",
        )
    })?;

    let (p12_bytes, p12_password) = {
        let scratch = Arc::clone(&scratch);
        tokio::task::spawn_blocking(move || -> anyhow::Result<(Vec<u8>, String)> {
            let cert_der_path =
                scratch.write("cert.der", cert_der, "temporary Apple certificate DER")?;
            let cert_pem_path = scratch.path("cert.pem");
            run_openssl_ok(
                &[
                    "x509",
                    "-inform",
                    "DER",
                    "-in",
                    cert_der_path.to_string_lossy().as_ref(),
                    "-out",
                    cert_pem_path.to_string_lossy().as_ref(),
                ],
                "failed to execute openssl x509 DER conversion",
                "Failed to convert Apple certificate format",
            )?;
            export_legacy_p12_blocking(&scratch, &key_path, &cert_pem_path)
        })
        .await
        .map_err(log_internal_err(
            "ios_signing_error",
            "Failed to export generated iOS certificate bundle",
        ))?
        .map_err(|e| {
            error!(error = %e, "failed to export generated iOS certificate bundle");
            internal_err("ios_signing_error", e.to_string())
        })?
    };

    let metadata = parse_p12_metadata(p12_bytes.clone(), p12_password.clone())
        .await
        .map_err(log_internal_err(
            "ios_signing_error",
            "Failed to inspect generated iOS certificate metadata",
        ))?;

    verify_p12_keychain_import_compatibility(p12_bytes.clone(), p12_password.clone())
        .await
        .map_err(log_internal_err(
            "ios_signing_error",
            "Generated iOS certificate bundle is not compatible with macOS keychain import",
        ))?;

    Ok(GeneratedApiCertificateBundle {
        certificate_id: created_cert.id,
        p12_base64: encode_b64(&p12_bytes),
        p12_password,
        metadata,
    })
}

async fn load_ios_settings(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> anyhow::Result<Option<IosSigningSettingsRow>> {
    let row = sqlx::query_as::<_, IosSigningSettingsRow>(
        "SELECT id, enabled, mode, team_id, export_method, bundle_ids_json,
                p12_filename, p12_encrypted, p12_password_encrypted, p12_fingerprint, p12_expires_at,
                api_key_id, api_issuer_id, api_private_key_encrypted, shared_api_key_id,
                updated_at, identity_id
         FROM pipeline_ios_signing_settings WHERE pipeline_id = ?1",
    )
    .bind(pipeline_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

async fn load_ios_profiles(
    executor: impl sqlx::SqliteExecutor<'_>,
    pipeline_id: &str,
) -> anyhow::Result<Vec<IosProvisioningProfileRow>> {
    let rows = sqlx::query_as::<_, IosProvisioningProfileRow>(
        "SELECT bundle_id, profile_filename, profile_encrypted, profile_uuid,
                profile_name, team_id, expires_at, checksum
         FROM pipeline_ios_provisioning_profiles
         WHERE pipeline_id = ?1 ORDER BY bundle_id ASC",
    )
    .bind(pipeline_id)
    .fetch_all(executor)
    .await?;
    Ok(rows)
}

async fn prune_ios_profiles(
    executor: impl sqlx::SqliteExecutor<'_>,
    pipeline_id: &str,
    active_bundle_ids: &[String],
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "DELETE FROM pipeline_ios_provisioning_profiles
         WHERE pipeline_id = ?1
           AND NOT EXISTS (
               SELECT 1 FROM json_each(?2)
               WHERE value = pipeline_ios_provisioning_profiles.bundle_id
           )",
    )
    .bind(pipeline_id)
    .bind(encode_bundle_ids(active_bundle_ids))
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

async fn load_ios_devices(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> anyhow::Result<Vec<IosDeviceRow>> {
    let rows = sqlx::query_as::<_, IosDeviceRow>(
        "SELECT id, device_id, udid, name, platform, status, added_at, last_synced_at
         FROM pipeline_ios_signing_devices
         WHERE pipeline_id = ?1 ORDER BY added_at DESC",
    )
    .bind(pipeline_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

fn device_cache_store_error(error: impl std::fmt::Display, operation: &'static str) -> ApiFailure {
    error!(%error, operation, "failed to persist cached Apple iOS devices");
    internal_err("store_error", "Failed to persist synced iOS device cache")
}

/// The API key the pipeline uses: the shared key when one is selected,
/// otherwise its own.
async fn load_api_credentials(
    pool: &SqlitePool,
    settings: &IosSigningSettingsRow,
    encryption_key: &[u8],
) -> anyhow::Result<Option<AppleApiCredentials>> {
    if let Some(id) = settings.shared_api_key_id.as_deref() {
        return app_store_connect_keys::load_credentials(pool, encryption_key, id).await;
    }
    let (Some(key_id), Some(issuer_id), Some(private_key_encrypted)) = (
        settings.api_key_id.clone(),
        settings.api_issuer_id.clone(),
        settings.api_private_key_encrypted.clone(),
    ) else {
        return Ok(None);
    };
    let private_key_pem = crypto::decrypt(&private_key_encrypted, encryption_key)?;
    Ok(Some(AppleApiCredentials {
        key_id,
        issuer_id,
        private_key_pem,
    }))
}

async fn upsert_ios_device_row<'e, E: sqlx::Executor<'e, Database = sqlx::Sqlite>>(
    executor: E,
    row_id: &str,
    pipeline_id: &str,
    udid: &str,
    remote: &apple_api::AppleDevice,
    now: i64,
    actor_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO pipeline_ios_signing_devices (
            id, pipeline_id, device_id, udid, name, platform, status,
            added_at, last_synced_at, created_by, updated_by, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?9, ?8, ?8)
         ON CONFLICT(pipeline_id, udid) DO UPDATE SET
            device_id = excluded.device_id,
            name = excluded.name,
            platform = excluded.platform,
            status = excluded.status,
            last_synced_at = excluded.last_synced_at,
            updated_by = excluded.updated_by,
            updated_at = excluded.updated_at",
    )
    .bind(row_id)
    .bind(pipeline_id)
    .bind(&remote.id)
    .bind(udid)
    .bind(&remote.attributes.name)
    .bind(&remote.attributes.platform)
    .bind(&remote.attributes.status)
    .bind(now)
    .bind(actor_id)
    .execute(executor)
    .await?;
    Ok(())
}

async fn upsert_cached_apple_devices(
    pool: &SqlitePool,
    pipeline_id: &str,
    actor_id: &str,
    devices: &[apple_api::AppleDevice],
) -> Result<(), ApiFailure> {
    let existing = load_ios_devices(pool, pipeline_id)
        .await
        .map_err(|error| device_cache_store_error(error, "load"))?;
    let mut existing_by_udid: HashMap<String, String> = existing
        .into_iter()
        .map(|row| (row.udid.to_uppercase(), row.id))
        .collect();
    let now = now_unix();
    let mut transaction = pool
        .begin()
        .await
        .map_err(|error| device_cache_store_error(error, "begin transaction"))?;

    for remote in devices {
        let udid = remote.attributes.udid.to_uppercase();
        let row_id = existing_by_udid
            .remove(&udid)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        upsert_ios_device_row(
            &mut *transaction,
            &row_id,
            pipeline_id,
            &udid,
            remote,
            now,
            actor_id,
        )
        .await
        .map_err(|error| device_cache_store_error(error, "upsert"))?;
    }

    transaction
        .commit()
        .await
        .map_err(|error| device_cache_store_error(error, "commit transaction"))?;
    Ok(())
}

struct StoredP12State {
    p12_base64: Option<String>,
    password: Option<String>,
    metadata: Option<ParsedP12Metadata>,
    was_reexported: bool,
}

async fn inspect_stored_p12(
    pipeline_id: &str,
    mode: IosSigningMode,
    mut p12_base64: Option<String>,
    mut password: Option<String>,
    warnings: &mut Vec<String>,
) -> Result<StoredP12State, ApiFailure> {
    let is_api = matches!(mode, IosSigningMode::Api);
    fn discard(warnings: &mut Vec<String>, warning: &str) -> StoredP12State {
        warnings.push(warning.to_string());
        StoredP12State {
            p12_base64: None,
            password: None,
            metadata: None,
            was_reexported: false,
        }
    }

    if is_api && (p12_base64.is_some() ^ password.is_some()) {
        warn!(pipeline_id = %pipeline_id, "stored API-mode p12 material is incomplete; forcing certificate regeneration");
        return Ok(discard(
            warnings,
            "Stored API-mode iOS certificate material was incomplete and will be regenerated",
        ));
    }

    let (Some(b64), Some(pw)) = (p12_base64.as_deref(), password.as_deref()) else {
        return Ok(StoredP12State {
            p12_base64,
            password,
            metadata: None,
            was_reexported: false,
        });
    };

    let p12_bytes = match decode_b64(b64) {
        Ok(bytes) => bytes,
        Err(e) if is_api => {
            warn!(pipeline_id = %pipeline_id, error = %e, "stored API-mode p12 payload is invalid; forcing certificate regeneration");
            return Ok(discard(
                warnings,
                "Stored API-mode iOS certificate payload was invalid and has been discarded",
            ));
        }
        Err(e) => {
            error!(error = %e, "invalid stored iOS p12 base64");
            return Err(internal_err(
                "invalid_state",
                "Stored iOS certificate material is invalid",
            ));
        }
    };
    if p12_bytes.is_empty() {
        return Ok(StoredP12State {
            p12_base64,
            password,
            metadata: None,
            was_reexported: false,
        });
    }

    let mut metadata = match parse_p12_metadata(p12_bytes.clone(), pw.to_string()).await {
        Ok(meta) => meta,
        Err(e) if is_api => {
            warn!(pipeline_id = %pipeline_id, error = %e, "stored API-mode p12/password pair is invalid; forcing certificate regeneration");
            return Ok(discard(
                warnings,
                "Stored API-mode iOS certificate password did not match certificate payload and has been discarded",
            ));
        }
        Err(e) => {
            error!(error = %e, "failed to inspect stored iOS p12 metadata");
            return Err(internal_err(
                "invalid_state",
                "Stored iOS certificate metadata could not be inspected",
            ));
        }
    };

    let mut was_reexported = false;
    if is_api
        && let Err(e) =
            verify_p12_keychain_import_compatibility(p12_bytes.clone(), pw.to_string()).await
    {
        warn!(pipeline_id = %pipeline_id, error = %e, "stored API-mode p12 fails macOS keychain import; attempting re-export with legacy encoding");
        let (new_bytes, new_password) = match reexport_p12_legacy(p12_bytes, pw.to_string()).await {
            Ok(pair) => pair,
            Err(e2) => {
                warn!(pipeline_id = %pipeline_id, error = %e2, "failed to re-export p12 with legacy encoding; forcing certificate regeneration");
                return Ok(discard(
                    warnings,
                    "Stored API-mode iOS certificate uses incompatible encoding and will be regenerated",
                ));
            }
        };
        if let Err(e2) =
            verify_p12_keychain_import_compatibility(new_bytes.clone(), new_password.clone()).await
        {
            warn!(pipeline_id = %pipeline_id, error = %e2, "re-exported p12 still fails keychain import; forcing certificate regeneration");
            return Ok(discard(
                warnings,
                "Stored API-mode iOS certificate could not be re-encoded for macOS compatibility and will be regenerated",
            ));
        }
        p12_base64 = Some(encode_b64(&new_bytes));
        metadata = parse_p12_metadata(new_bytes, new_password.clone())
            .await
            .unwrap_or(metadata);
        password = Some(new_password);
        was_reexported = true;
        warnings.push("Re-exported stored iOS certificate with macOS-compatible encoding".into());
    }

    info!(
        pipeline_id = %pipeline_id,
        mode = mode_str(mode),
        expires_at = ?metadata.expires_at,
        serial = ?metadata.serial_number.as_deref(),
        "inspected stored iOS certificate before asset sync"
    );

    if is_api && metadata.expires_at.is_some_and(|exp| exp <= now_unix()) {
        warn!(pipeline_id = %pipeline_id, "stored API-mode iOS certificate is expired; forcing certificate regeneration");
        return Ok(discard(
            warnings,
            "Stored API-mode iOS certificate has expired and will be regenerated",
        ));
    }

    Ok(StoredP12State {
        p12_base64,
        password,
        metadata: Some(metadata),
        was_reexported,
    })
}

async fn sync_ios_signing_assets(
    pool: &SqlitePool,
    encryption_key: &[u8],
    pipeline_id: &str,
    settings: &IosSigningSettingsRow,
    actor_id: &str,
    creds: &AppleApiCredentials,
) -> Result<(usize, Vec<String>), ApiFailure> {
    let bundle_ids = parse_bundle_ids(&settings.bundle_ids_json);
    if bundle_ids.is_empty() {
        return Err(bad_request(
            "invalid_state",
            "iOS signing sync requires at least one configured bundle identifier",
        ));
    }

    let client = reqwest::Client::new();
    let remote_devices = apple_api::list_devices(&client, creds).await?;
    let bundle_by_identifier: HashMap<String, apple_api::AppleBundleId> =
        apple_api::list_bundle_ids(&client, creds, &bundle_ids)
            .await?
            .into_iter()
            .map(|record| (record.attributes.identifier.clone(), record))
            .collect();

    let missing_bundle_ids: Vec<&str> = bundle_ids
        .iter()
        .filter(|id| !bundle_by_identifier.contains_key(id.as_str()))
        .map(String::as_str)
        .collect();
    if !missing_bundle_ids.is_empty() {
        return Err(bad_request(
            "invalid_state",
            format!(
                "These bundle identifiers are not available in Apple Developer account: {}",
                missing_bundle_ids.join(", ")
            ),
        ));
    }

    let cert_records = apple_api::list_distribution_certificates(&client, creds).await?;
    let mut warnings = Vec::new();
    let mode = parse_mode(&settings.mode);

    let existing_p12 = decrypt_secret(
        settings.p12_encrypted.as_deref(),
        encryption_key,
        "Failed to load stored iOS certificate material",
    )?;
    let existing_password = decrypt_secret(
        settings.p12_password_encrypted.as_deref(),
        encryption_key,
        "Failed to load stored iOS certificate password",
    )?;

    let stored = inspect_stored_p12(
        pipeline_id,
        mode,
        existing_p12,
        existing_password,
        &mut warnings,
    )
    .await?;

    let mut selected_certificate_id = stored
        .metadata
        .as_ref()
        .and_then(|meta| meta.serial_number.as_deref())
        .and_then(|serial| find_matching_cert_id(&cert_records, serial));

    let should_generate_cert = selected_certificate_id.is_none()
        && matches!(mode, IosSigningMode::Api)
        && (stored.p12_base64.is_none() || stored.password.is_none() || stored.metadata.is_some());

    // The certificate is stored on this pipeline before any profile is
    // generated, so a failure below never leaves Apple holding a certificate
    // whose private key is gone.
    let mut generated_certificate = None;
    if should_generate_cert {
        let authority = AppleTeamCertificates {
            client: &client,
            creds,
        };
        let certificate = obtain_team_certificate(
            pool,
            encryption_key,
            settings,
            actor_id,
            &creds.issuer_id,
            &authority,
            &mut warnings,
        )
        .await?;
        selected_certificate_id = Some(certificate.certificate_id.clone());
        generated_certificate = Some(certificate);
    }

    if selected_certificate_id.is_none() {
        if stored.metadata.is_some() && matches!(mode, IosSigningMode::Hybrid) {
            return Err(bad_request(
                "invalid_state",
                "Stored hybrid-mode p12 certificate does not match any Apple IOS_DISTRIBUTION certificate; upload matching material or switch to API mode and sync",
            ));
        }
        if stored.metadata.is_some() && generated_certificate.is_none() {
            return Err(bad_request(
                "invalid_state",
                "Stored iOS p12 certificate does not match any Apple distribution certificate and no replacement certificate could be generated",
            ));
        }
        selected_certificate_id = cert_records.first().map(|r| r.id.clone());
    }

    let Some(certificate_id) = selected_certificate_id else {
        return Err(bad_request(
            "invalid_state",
            "No iOS distribution certificate is available in Apple account for profile generation",
        ));
    };

    if matches!(mode, IosSigningMode::Api)
        && stored.p12_base64.is_none()
        && generated_certificate.is_none()
    {
        warnings.push(
            "No local iOS .p12 certificate bundle is stored for API mode; profile sync can proceed but signed iOS builds may fail until certificate material is available".to_string(),
        );
    }

    let export_method = IosExportMethod::from_stored(&settings.export_method);
    let enabled_device_ids: Vec<String> = match export_method {
        IosExportMethod::AdHoc => remote_devices
            .iter()
            .filter(|device| device.attributes.status.eq_ignore_ascii_case("ENABLED"))
            .map(|device| device.id.clone())
            .collect(),
        // App Store profiles must not list devices.
        IosExportMethod::AppStore => Vec::new(),
    };
    if export_method == IosExportMethod::AdHoc && enabled_device_ids.is_empty() {
        warnings.push(
            "No enabled Apple devices found; generated profiles may not install on devices"
                .to_string(),
        );
    }

    let (generated_profiles, profile_warnings) = generate_ios_profiles(
        &client,
        creds,
        &bundle_ids,
        &bundle_by_identifier,
        &certificate_id,
        &enabled_device_ids,
        export_method,
    )
    .await?;
    warnings.extend(profile_warnings);

    if stored.was_reexported
        && generated_certificate.is_none()
        && let Some((p12_base64, password)) =
            stored.p12_base64.as_deref().zip(stored.password.as_deref())
    {
        store_p12(
            pool,
            encryption_key,
            &settings.id,
            actor_id,
            None,
            p12_base64,
            password,
            stored.metadata.as_ref(),
        )
        .await?;
    }

    persist_generated_ios_profiles(
        pool,
        encryption_key,
        pipeline_id,
        settings.team_id.as_deref(),
        actor_id,
        generated_profiles,
    )
    .await?;

    prune_ios_profiles(pool, pipeline_id, &bundle_ids)
        .await
        .map_err(map_store_error(
            "Failed to reconcile generated provisioning profiles",
        ))?;

    upsert_cached_apple_devices(pool, pipeline_id, actor_id, &remote_devices).await?;

    Ok((bundle_ids.len(), warnings))
}

async fn store_api_certificate(
    pool: &SqlitePool,
    encryption_key: &[u8],
    settings_id: &str,
    actor_id: &str,
    certificate: &GeneratedApiCertificateBundle,
) -> Result<(), ApiFailure> {
    store_p12(
        pool,
        encryption_key,
        settings_id,
        actor_id,
        Some("ios-distribution-api.p12"),
        &certificate.p12_base64,
        &certificate.p12_password,
        Some(&certificate.metadata),
    )
    .await
}

/// Stores a certificate bundle on the pipeline. Without a `filename` or an
/// expiry date the pipeline keeps the one it has.
#[allow(clippy::too_many_arguments)]
async fn store_p12(
    pool: &SqlitePool,
    encryption_key: &[u8],
    settings_id: &str,
    actor_id: &str,
    filename: Option<&str>,
    p12_base64: &str,
    password: &str,
    metadata: Option<&ParsedP12Metadata>,
) -> Result<(), ApiFailure> {
    let message = "Failed to persist iOS certificate material";
    sqlx::query(
        "UPDATE pipeline_ios_signing_settings
         SET p12_filename = COALESCE(?1, p12_filename),
             p12_encrypted = ?2, p12_password_encrypted = ?3, p12_fingerprint = ?4,
             p12_expires_at = COALESCE(?5, p12_expires_at), updated_by = ?6, updated_at = ?7
         WHERE id = ?8",
    )
    .bind(filename)
    .bind(encrypt_secret(p12_base64, encryption_key, message)?)
    .bind(encrypt_secret(password, encryption_key, message)?)
    .bind(metadata.and_then(|metadata| metadata.fingerprint.as_deref()))
    .bind(metadata.and_then(|metadata| metadata.expires_at))
    .bind(actor_id)
    .bind(now_unix())
    .bind(settings_id)
    .execute(pool)
    .await
    .map_err(map_store_error(message))?;
    Ok(())
}

/// Lists and creates an Apple team's distribution certificates.
trait TeamCertificateAuthority {
    async fn list(&self) -> Result<Vec<apple_api::AppleCertificate>, ApiFailure>;
    async fn create(&self) -> Result<GeneratedApiCertificateBundle, ApiFailure>;
    /// Undo `create` for a certificate that could not be kept.
    async fn revoke(&self, certificate_id: &str);
}

struct AppleTeamCertificates<'a> {
    client: &'a reqwest::Client,
    creds: &'a AppleApiCredentials,
}

impl TeamCertificateAuthority for AppleTeamCertificates<'_> {
    async fn list(&self) -> Result<Vec<apple_api::AppleCertificate>, ApiFailure> {
        apple_api::list_distribution_certificates(self.client, self.creds).await
    }

    async fn create(&self) -> Result<GeneratedApiCertificateBundle, ApiFailure> {
        generate_api_certificate_bundle(self.client, self.creds).await
    }

    async fn revoke(&self, certificate_id: &str) {
        revoke_unusable_certificate(self.client, self.creds, certificate_id).await;
    }
}

/// One lock per Apple team, so pipelines syncing at the same time cannot each
/// create a certificate.
fn team_certificate_lock(issuer_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Default::default);
    LOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(issuer_id.to_string())
        .or_default()
        .clone()
}

/// A certificate that another API-mode pipeline of the same Apple team created
/// and that Apple still lists.
async fn find_team_certificate(
    pool: &SqlitePool,
    encryption_key: &[u8],
    settings_id: &str,
    issuer_id: &str,
    records: &[apple_api::AppleCertificate],
) -> Result<Option<GeneratedApiCertificateBundle>, ApiFailure> {
    let candidates: Vec<(String, String)> = sqlx::query_as(
        "SELECT s.p12_encrypted, s.p12_password_encrypted
         FROM pipeline_ios_signing_settings s
         LEFT JOIN app_store_connect_keys k ON k.id = s.shared_api_key_id
         WHERE s.id != ?1
           AND s.mode = 'api'
           AND s.p12_encrypted IS NOT NULL
           AND s.p12_password_encrypted IS NOT NULL
           AND CASE WHEN k.id IS NULL THEN s.api_issuer_id ELSE k.issuer_id END = ?2
         ORDER BY s.updated_at DESC",
    )
    .bind(settings_id)
    .bind(issuer_id)
    .fetch_all(pool)
    .await
    .map_err(map_store_error("Failed to load iOS certificate material"))?;

    for (p12_encrypted, password_encrypted) in candidates {
        let (Ok(p12_base64), Ok(p12_password)) = (
            crypto::decrypt(&p12_encrypted, encryption_key),
            crypto::decrypt(&password_encrypted, encryption_key),
        ) else {
            continue;
        };
        let Ok(p12_bytes) = decode_b64(&p12_base64) else {
            continue;
        };
        let Ok(metadata) = parse_p12_metadata(p12_bytes, p12_password.clone()).await else {
            continue;
        };
        if metadata.expires_at.is_some_and(|exp| exp <= now_unix()) {
            continue;
        }
        let Some(certificate_id) = metadata
            .serial_number
            .as_deref()
            .and_then(|serial| find_matching_cert_id(records, serial))
        else {
            continue;
        };
        return Ok(Some(GeneratedApiCertificateBundle {
            certificate_id,
            p12_base64,
            p12_password,
            metadata,
        }));
    }
    Ok(None)
}

/// Gives an API-mode pipeline a distribution certificate and stores it on the
/// pipeline: the team's existing one when another pipeline has it, otherwise
/// a new one from Apple. Apple allows only a few per team.
async fn obtain_team_certificate(
    pool: &SqlitePool,
    encryption_key: &[u8],
    settings: &IosSigningSettingsRow,
    actor_id: &str,
    issuer_id: &str,
    authority: &impl TeamCertificateAuthority,
    warnings: &mut Vec<String>,
) -> Result<GeneratedApiCertificateBundle, ApiFailure> {
    let lock = team_certificate_lock(issuer_id);
    let _team = lock.lock().await;

    // Listed under the lock, so a certificate another sync just created counts.
    let records = authority.list().await?;
    if let Some(certificate) =
        find_team_certificate(pool, encryption_key, &settings.id, issuer_id, &records).await?
    {
        store_api_certificate(pool, encryption_key, &settings.id, actor_id, &certificate).await?;
        warnings.push(
            "Reused the team's iOS distribution certificate from another pipeline".to_string(),
        );
        return Ok(certificate);
    }

    let certificate = authority.create().await?;
    if let Err(error) =
        store_api_certificate(pool, encryption_key, &settings.id, actor_id, &certificate).await
    {
        error!(
            certificate_id = %certificate.certificate_id,
            "created an Apple distribution certificate but could not store it"
        );
        authority.revoke(&certificate.certificate_id).await;
        return Err(error);
    }
    warnings.push("Generated a new iOS distribution certificate bundle".to_string());
    Ok(certificate)
}

async fn generate_ios_profiles(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
    bundle_ids: &[String],
    bundle_records: &HashMap<String, apple_api::AppleBundleId>,
    certificate_id: &str,
    device_ids: &[String],
    export_method: IosExportMethod,
) -> Result<(Vec<GeneratedIosProfile>, Vec<String>), ApiFailure> {
    let mut profiles = Vec::with_capacity(bundle_ids.len());
    let mut warnings = Vec::new();
    let certificate_ids = [certificate_id.to_string()];
    for bundle_id in bundle_ids {
        let bundle_record = &bundle_records[bundle_id];
        let created = apple_api::create_profile(
            client,
            creds,
            apple_api::profile_type_for_export(export_method),
            &profile_name_for_bundle(bundle_id, export_method),
            &bundle_record.id,
            &certificate_ids,
            device_ids,
        )
        .await?;
        let content = created
            .attributes
            .profile_content
            .as_deref()
            .ok_or_else(|| {
                bad_gateway(
                    "apple_api_error",
                    format!("Apple profile for '{bundle_id}' has no content"),
                )
            })?;
        let bytes = decode_b64(content).map_err(|error| {
            error!(%error, %bundle_id, "failed to decode Apple profile content");
            bad_gateway(
                "apple_api_error",
                format!("Apple returned invalid profile content for '{bundle_id}'"),
            )
        })?;
        if bytes.is_empty() || bytes.len() > MAX_PROFILE_BYTES {
            return Err(bad_gateway(
                "apple_api_error",
                format!("Apple profile for '{bundle_id}' has an invalid size"),
            ));
        }

        let parsed = match parse_provisioning_profile(bytes.clone()).await {
            Ok(parsed) if parsed.bundle_id == *bundle_id || parsed.bundle_id == "*" => Some(parsed),
            Ok(parsed) => {
                return Err(bad_gateway(
                    "apple_api_error",
                    format!(
                        "Generated profile for '{bundle_id}' contains bundle '{}'",
                        parsed.bundle_id
                    ),
                ));
            }
            Err(error) => {
                warn!(%bundle_id, %error, "failed to parse generated profile; using Apple metadata");
                warnings.push(format!(
                    "Generated profile for '{bundle_id}' could not be parsed locally"
                ));
                None
            }
        };
        profiles.push((bundle_id.clone(), bytes, parsed, created));
    }
    Ok((profiles, warnings))
}

struct IosProfileRowUpsert<'a> {
    pipeline_id: &'a str,
    bundle_id: String,
    filename: Option<String>,
    encrypted: Option<String>,
    profile_uuid: Option<String>,
    profile_name: Option<String>,
    team_id: Option<String>,
    expires_at: Option<i64>,
    checksum: String,
    actor_id: &'a str,
    now: i64,
}

async fn upsert_ios_profile_row<'e, E: sqlx::Executor<'e, Database = sqlx::Sqlite>>(
    executor: E,
    row: IosProfileRowUpsert<'_>,
    error_message: &'static str,
) -> Result<(), ApiFailure> {
    sqlx::query(
        "INSERT INTO pipeline_ios_provisioning_profiles (
            id, pipeline_id, bundle_id, profile_filename, profile_encrypted,
            profile_uuid, profile_name, team_id, expires_at, checksum,
            created_by, updated_by, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12, ?12)
         ON CONFLICT(pipeline_id, bundle_id) DO UPDATE SET
            profile_filename = excluded.profile_filename,
            profile_encrypted = excluded.profile_encrypted,
            profile_uuid = excluded.profile_uuid,
            profile_name = excluded.profile_name,
            team_id = excluded.team_id,
            expires_at = excluded.expires_at,
            checksum = excluded.checksum,
            updated_by = excluded.updated_by,
            updated_at = excluded.updated_at",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(row.pipeline_id)
    .bind(row.bundle_id)
    .bind(row.filename)
    .bind(row.encrypted)
    .bind(row.profile_uuid)
    .bind(row.profile_name)
    .bind(row.team_id)
    .bind(row.expires_at)
    .bind(row.checksum)
    .bind(row.actor_id)
    .bind(row.now)
    .execute(executor)
    .await
    .map_err(map_store_error(error_message))?;
    Ok(())
}

async fn persist_generated_ios_profiles(
    pool: &SqlitePool,
    encryption_key: &[u8],
    pipeline_id: &str,
    fallback_team_id: Option<&str>,
    actor_id: &str,
    profiles: Vec<GeneratedIosProfile>,
) -> Result<(), ApiFailure> {
    let now = now_unix();
    for (bundle_id, bytes, parsed, created) in profiles {
        let encrypted = encrypt_secret(
            &encode_b64(&bytes),
            encryption_key,
            "Failed to encrypt generated iOS provisioning profile",
        )?;
        let checksum = hex::encode(Sha256::digest(&bytes));
        let profile_uuid = parsed
            .as_ref()
            .and_then(|p| p.profile_uuid.clone())
            .or(created.attributes.uuid);
        let profile_name = parsed
            .as_ref()
            .and_then(|p| p.profile_name.clone())
            .or(Some(created.attributes.name));
        let expires_at = parsed.as_ref().and_then(|p| p.expires_at).or_else(|| {
            created
                .attributes
                .expiration_date
                .as_deref()
                .and_then(parse_rfc3339_ts)
        });
        let team_id = parsed
            .and_then(|p| p.team_id)
            .or_else(|| fallback_team_id.map(str::to_string));
        let filename = generate_profile_filename(&bundle_id, profile_uuid.as_deref());

        upsert_ios_profile_row(
            pool,
            IosProfileRowUpsert {
                pipeline_id,
                bundle_id,
                filename: Some(filename),
                encrypted,
                profile_uuid,
                profile_name,
                team_id,
                expires_at,
                checksum,
                actor_id,
                now,
            },
            "Failed to persist generated provisioning profile",
        )
        .await?;
    }
    Ok(())
}

async fn audit_pipeline_event(
    pool: &SqlitePool,
    actor_id: &str,
    action: &str,
    pipeline_id: &str,
    details: serde_json::Value,
) {
    let serialized = details.to_string();
    crate::store::audit_event(
        pool,
        Some(actor_id),
        action,
        "pipeline",
        Some(pipeline_id),
        Some(&serialized),
    )
    .await;
}

async fn load_pipeline_api_context(
    pool: &SqlitePool,
    encryption_key: &[u8],
    pipeline_id: &str,
    store_err_msg: &'static str,
    missing_creds_msg: &'static str,
) -> Result<(IosSigningSettingsRow, AppleApiCredentials), ApiFailure> {
    let settings = load_ios_settings(pool, pipeline_id)
        .await
        .map_err(map_store_error(store_err_msg))?
        .ok_or_else(|| {
            bad_request(
                "invalid_state",
                "iOS signing is not configured for this pipeline",
            )
        })?;
    let creds = load_api_credentials(pool, &settings, encryption_key)
        .await
        .map_err(log_internal_err(
            "decryption_error",
            "Failed to decrypt App Store Connect credentials",
        ))?
        .ok_or_else(|| bad_request("invalid_state", missing_creds_msg))?;
    Ok((settings, creds))
}

/// Whether the pipeline can register devices with Apple: iOS signing with
/// an App Store Connect key.
pub(crate) async fn can_register_devices(state: &AppState, pipeline_id: &str) -> bool {
    match load_ios_settings(&state.db, pipeline_id).await {
        Ok(Some(settings)) => matches!(
            load_api_credentials(&state.db, &settings, &state.encryption_key).await,
            Ok(Some(_))
        ),
        _ => false,
    }
}

/// Register a device with Apple for a pipeline's signing and refresh its
/// profiles, for a phone registering itself from the install page.
pub(crate) async fn register_device_for_pipeline(
    state: &AppState,
    pipeline_id: &str,
    udid: &str,
    name: &str,
    actor_user_id: &str,
    actor_email: &str,
) -> Result<(), ApiFailure> {
    let pool = state.db.clone();
    let pipeline_id = pipeline_id.to_string();
    let udid = udid.to_string();
    let (settings, creds) = load_pipeline_api_context(
        &pool,
        &state.encryption_key,
        &pipeline_id,
        "Failed to register iOS device",
        "App Store Connect API credentials are required to register devices",
    )
    .await?;

    let client = reqwest::Client::new();
    let remote = apple_api::register_device(&client, &creds, &udid, name, "IOS").await?;

    let now = now_unix();
    let row_id = sqlx::query_scalar(
        "SELECT id FROM pipeline_ios_signing_devices WHERE pipeline_id = ?1 AND udid = ?2",
    )
    .bind(&pipeline_id)
    .bind(&udid)
    .fetch_optional(&pool)
    .await
    .map_err(map_store_error("Failed to register iOS device"))?
    .unwrap_or_else(|| Uuid::new_v4().to_string());
    upsert_ios_device_row(
        &pool,
        &row_id,
        &pipeline_id,
        &udid,
        &remote,
        now,
        actor_user_id,
    )
    .await
    .map_err(map_store_error("Failed to register iOS device"))?;

    audit_pipeline_event(
        &pool,
        actor_user_id,
        "pipeline_ios_device_registered",
        &pipeline_id,
        serde_json::json!({
            "pipeline_id": &pipeline_id,
            "udid": &udid,
            "device_name": &remote.attributes.name,
            "platform": &remote.attributes.platform,
            "actor": actor_email,
        }),
    )
    .await;

    if matches!(
        parse_mode(&settings.mode),
        IosSigningMode::Api | IosSigningMode::Hybrid
    ) {
        match sync_ios_signing_assets(
            &pool,
            &state.encryption_key,
            &pipeline_id,
            &settings,
            actor_user_id,
            &creds,
        )
        .await
        {
            Ok((updated_profiles, sync_warnings)) => {
                audit_pipeline_event(
                    &pool,
                    actor_user_id,
                    "pipeline_ios_signing_sync",
                    &pipeline_id,
                    serde_json::json!({
                        "pipeline_id": &pipeline_id,
                        "actor": actor_email,
                        "trigger": "device_register",
                        "updated_profiles": updated_profiles,
                        "warnings_count": sync_warnings.len(),
                    }),
                )
                .await;
            }
            Err((status, err)) => {
                warn!(
                    pipeline_id = %pipeline_id,
                    actor = %actor_email,
                    code = %err.code,
                    error = %err.error,
                    http_status = %status,
                    "iOS profile sync after device registration failed"
                );
            }
        }
    }

    Ok(())
}

pub async fn get_job_ios_signing(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
    headers: HeaderMap,
) -> ApiResult<RunnerIosSigningResponse> {
    runner_auth.require(&runner_id)?;

    let pipeline_id =
        require_active_job_signing_grant(&state.db, &job_id, &runner_id, &headers).await?;
    job_ios_signing(&state.db, &state.encryption_key, &pipeline_id, &job_id)
        .await
        .map(Json)
}

const USE_AN_IDENTITY: &str = "Add a valid one to the app's signing library, name it under `signing` in the workflow file, then run the build again.";
const REPLACE_IN_LIBRARY: &str =
    "Replace it in the app's signing library, then run the build again.";

fn expired_on(expired_at: i64) -> String {
    DateTime::<Utc>::from_timestamp(expired_at, 0).map_or_else(
        || "has expired".to_string(),
        |date| format!("expired on {}", date.format("%Y-%m-%d")),
    )
}

fn certificate_expired(filename: &str, expired_at: i64, fix: &str) -> ApiFailure {
    conflict(
        "signing_expired",
        format!(
            "The iOS distribution certificate {filename} {}. {fix}",
            expired_on(expired_at)
        ),
    )
}

/// `expired` holds each profile's bundle ID and end.
fn profiles_expired(expired: &[(String, i64)], fix: &str) -> ApiFailure {
    let named: Vec<String> = expired
        .iter()
        .map(|(bundle_id, at)| format!("the one for {bundle_id} {}", expired_on(*at)))
        .collect();
    conflict(
        "signing_expired",
        format!(
            "iOS signing has no provisioning profiles that are still valid: {}. {fix}",
            named.join(", ")
        ),
    )
}

/// Fails the build when its certificate has expired or no profile is left that
/// is valid, and leaves out an expired profile next to a valid one. The dates
/// come from the files: `stored_ends`, by bundle ID, counts only for a profile
/// that cannot be read here.
async fn without_expired_files(
    mut bundle: RunnerIosSigningBundle,
    stored_ends: &HashMap<String, i64>,
    fix: &str,
) -> Result<RunnerIosSigningBundle, ApiFailure> {
    let now = now_unix();
    if let Ok(p12) = decode_b64(&bundle.p12_base64)
        && let Ok(Some(end)) = last_certificate_end(p12, bundle.p12_password.clone()).await
        && end <= now
    {
        return Err(certificate_expired(&bundle.p12_filename, end, fix));
    }
    let mut expired = Vec::new();
    let mut valid = Vec::new();
    for profile in bundle.provisioning_profiles {
        let read = match decode_b64(&profile.profile_base64) {
            Ok(bytes) => parse_provisioning_profile(bytes)
                .await
                .ok()
                .and_then(|parsed| parsed.expires_at),
            Err(_) => None,
        };
        match read.or_else(|| stored_ends.get(&profile.bundle_id).copied()) {
            Some(end) if end <= now => expired.push((profile.bundle_id, end)),
            _ => valid.push(profile),
        }
    }
    if valid.is_empty() && !expired.is_empty() {
        return Err(profiles_expired(&expired, fix));
    }
    bundle.provisioning_profiles = valid;
    Ok(bundle)
}

/// The iOS signing a build of `pipeline_id` gets: its workflow's identity,
/// else the identity the pipeline picks, else the pipeline's own files.
pub(crate) async fn job_ios_signing(
    pool: &SqlitePool,
    encryption_key: &[u8],
    pipeline_id: &str,
    job_id: &str,
) -> Result<RunnerIosSigningResponse, ApiFailure> {
    // A workflow that names an identity signs with it instead of the
    // pipeline's settings.
    if let Some(bundle) =
        crate::signing_identities::job_ios_bundle(pool, encryption_key, job_id).await?
    {
        return Ok(RunnerIosSigningResponse {
            bundle: Some(without_expired_files(bundle, &HashMap::new(), REPLACE_IN_LIBRARY).await?),
        });
    }

    let Some(settings) = load_ios_settings(pool, pipeline_id)
        .await
        .map_err(map_store_error("Failed to load iOS signing settings"))?
    else {
        return Ok(RunnerIosSigningResponse { bundle: None });
    };
    if settings.enabled == 0 {
        return Ok(RunnerIosSigningResponse { bundle: None });
    }
    if let (IosSigningMode::Manual, Some(identity_id)) =
        (parse_mode(&settings.mode), settings.identity_id.as_deref())
    {
        let bundle =
            crate::signing_identities::pipeline_ios_bundle(pool, encryption_key, identity_id)
                .await?;
        return Ok(RunnerIosSigningResponse {
            bundle: Some(without_expired_files(bundle, &HashMap::new(), REPLACE_IN_LIBRARY).await?),
        });
    }

    let missing = |msg: &str| internal_err("incomplete_signing_profile", msg);
    let team_id = settings
        .team_id
        .clone()
        .ok_or_else(|| missing("iOS signing is enabled but team_id is missing"))?;
    let p12_filename = settings.p12_filename.clone().ok_or_else(|| {
        missing("iOS signing is enabled but p12 filename is missing; name an identity under `signing` in the workflow file")
    })?;
    let p12_base64 = decrypt_secret(
        settings.p12_encrypted.as_deref(),
        encryption_key,
        "Failed to load iOS certificate",
    )?
    .ok_or_else(|| {
        missing("iOS signing is enabled but p12 payload is missing; name an identity under `signing` in the workflow file")
    })?;
    let p12_password = decrypt_secret(
        settings.p12_password_encrypted.as_deref(),
        encryption_key,
        "Failed to load iOS certificate password",
    )?
    .ok_or_else(|| {
        missing("iOS signing is enabled but p12 password is missing; name an identity under `signing` in the workflow file")
    })?;

    let p12_bytes = decode_b64(&p12_base64).map_err(log_internal_err(
        "incomplete_signing_profile",
        "Stored iOS signing certificate payload is invalid; name an identity under `signing` in the workflow file",
    ))?;
    parse_p12_metadata(p12_bytes, p12_password.clone())
        .await
        .map_err(log_internal_err("incomplete_signing_profile", "Stored iOS signing certificate password does not match certificate payload; name an identity under `signing` in the workflow file"))?;

    let active_bundle_ids: HashSet<String> = parse_bundle_ids(&settings.bundle_ids_json)
        .into_iter()
        .collect();
    let profile_rows: Vec<_> = load_ios_profiles(pool, pipeline_id)
        .await
        .map_err(map_store_error("Failed to load iOS provisioning profiles"))?
        .into_iter()
        .filter(|row| active_bundle_ids.contains(&row.bundle_id))
        .collect();
    if profile_rows.is_empty() {
        return Err(missing(
            "iOS signing is enabled but no provisioning profiles are configured",
        ));
    }

    let stored_ends: HashMap<String, i64> = profile_rows
        .iter()
        .filter_map(|row| Some((row.bundle_id.clone(), row.expires_at?)))
        .collect();
    let mut provisioning_profiles = Vec::with_capacity(profile_rows.len());
    for row in profile_rows {
        let profile_filename = row.profile_filename.unwrap_or_else(|| {
            generate_profile_filename(&row.bundle_id, row.profile_uuid.as_deref())
        });
        let profile_base64 = decrypt_secret(
            row.profile_encrypted.as_deref(),
            encryption_key,
            "Failed to load iOS provisioning profile",
        )?
        .ok_or_else(|| {
            internal_err(
                "incomplete_signing_profile",
                format!(
                    "iOS provisioning profile payload is missing for bundle '{}'",
                    row.bundle_id
                ),
            )
        })?;
        provisioning_profiles.push(RunnerIosProvisioningProfile {
            bundle_id: row.bundle_id,
            profile_filename,
            profile_base64,
            profile_uuid: row.profile_uuid,
            profile_name: row.profile_name,
        });
    }

    let bundle = RunnerIosSigningBundle {
        enabled: true,
        mode: parse_mode(&settings.mode),
        team_id,
        export_method: IosExportMethod::from_stored(&settings.export_method),
        p12_filename,
        p12_base64,
        p12_password,
        provisioning_profiles,
    };
    Ok(RunnerIosSigningResponse {
        bundle: Some(without_expired_files(bundle, &stored_ends, USE_AN_IDENTITY).await?),
    })
}

#[cfg(test)]
mod job_tests;
#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::app_store_connect_keys::tests::{insert_shared_key, insert_signing, signing_pool};

    const KEY: [u8; 32] = [7u8; 32];

    /// A self-signed certificate and key as a .p12, like one Apple issues.
    pub(super) fn test_p12(serial: &str) -> (Vec<u8>, String) {
        p12_with_life(serial, false)
    }

    /// `test_p12`, but one that expired in the year 2000.
    pub(super) fn expired_p12(serial: &str) -> (Vec<u8>, String) {
        p12_with_life(serial, true)
    }

    fn p12_with_life(serial: &str, expired: bool) -> (Vec<u8>, String) {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key.pem");
        let request = dir.path().join("request.pem");
        let cert = dir.path().join("cert.pem");
        let p12 = dir.path().join("cert.p12");
        let run = |args: &[&str]| {
            let output = Command::new("openssl").args(args).output().unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        run(&[
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=iPhone Distribution: Test",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            request.to_str().unwrap(),
        ]);
        if expired {
            // `x509 -days 0` would do on OpenSSL, but the LibreSSL of a Mac
            // refuses it. `ca` takes the dates on both.
            let file = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
            fs::write(file("index.txt"), "").unwrap();
            fs::write(file("serial"), format!("{serial}\n")).unwrap();
            fs::create_dir(file("certs")).unwrap();
            let config = format!(
                "[ca]\ndefault_ca = test\n[test]\ndatabase = {}\nserial = {}\n\
                 new_certs_dir = {}\ndefault_md = sha256\npolicy = any\n\
                 [any]\ncommonName = supplied\n",
                file("index.txt"),
                file("serial"),
                file("certs"),
            );
            fs::write(file("ca.cnf"), config).unwrap();
            run(&[
                "ca",
                "-config",
                &file("ca.cnf"),
                "-selfsign",
                "-keyfile",
                key.to_str().unwrap(),
                "-in",
                request.to_str().unwrap(),
                "-startdate",
                "20000101000000Z",
                "-enddate",
                "20000102000000Z",
                "-batch",
                "-notext",
                "-out",
                cert.to_str().unwrap(),
            ]);
        } else {
            run(&[
                "x509",
                "-req",
                "-in",
                request.to_str().unwrap(),
                "-signkey",
                key.to_str().unwrap(),
                "-days",
                "30",
                "-set_serial",
                &format!("0x{serial}"),
                "-out",
                cert.to_str().unwrap(),
            ]);
        }
        run(&[
            "pkcs12",
            "-export",
            "-inkey",
            key.to_str().unwrap(),
            "-in",
            cert.to_str().unwrap(),
            "-out",
            p12.to_str().unwrap(),
            "-passout",
            "pass:secret",
        ]);
        (fs::read(p12).unwrap(), "secret".to_string())
    }

    /// Oore on Linux stores a certificate a Mac builder has to import later.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn linux_accepts_only_a_p12_a_mac_imports_and_can_make_one() {
        let scratch = SigningScratch::new().unwrap();
        let path = |name: &str| scratch.path(name).to_string_lossy().into_owned();
        let (key, cert, modern) = (path("key"), path("cert"), path("modern.p12"));
        for args in [
            vec![
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=Test", "-keyout",
                &key, "-out", &cert,
            ],
            vec![
                "pkcs12",
                "-export",
                "-inkey",
                &key,
                "-in",
                &cert,
                "-out",
                &modern,
                "-passout",
                "pass:secret",
            ],
        ] {
            run_openssl_ok(&args, "openssl", "openssl").unwrap();
        }
        let modern = fs::read(&modern).unwrap();
        let verify = verify_p12_keychain_import_compatibility;
        let password = || "secret".to_string();
        assert!(verify(modern.clone(), password()).await.is_err());

        let (legacy, new_password) = reexport_p12_legacy(modern, password()).await.unwrap();
        verify(legacy.clone(), new_password).await.unwrap();
        assert!(verify(legacy, "wrong".to_string()).await.is_err());
    }

    #[test]
    fn no_command_in_this_module_takes_a_password_flag() {
        let source = include_str!("pipeline_ios_signing.rs");
        let production = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        for flag in ['p', 'P'] {
            let literal = format!("\"-{flag}\"");
            assert!(
                !production.contains(&literal),
                "{literal} would put a password on a process command line"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn keychain_import_check_accepts_the_right_password_only() {
        let (p12, password) = test_p12("5a");
        let (p12, password) = reexport_p12_legacy(p12, password).await.unwrap();
        verify_p12_keychain_import_compatibility(p12.clone(), password)
            .await
            .unwrap();
        verify_p12_keychain_import_compatibility(p12, "wrong".to_string())
            .await
            .unwrap_err();
    }

    /// An Apple team that issues the same certificate each time and counts how
    /// often it is asked to.
    struct FakeTeam {
        certificate: GeneratedApiCertificateBundle,
        issued: StdMutex<Vec<apple_api::AppleCertificate>>,
        created: AtomicUsize,
    }

    impl FakeTeam {
        async fn new(serial: &str) -> Self {
            Self::issuing(test_p12(serial), serial).await
        }

        async fn issuing((p12, password): (Vec<u8>, String), serial: &str) -> Self {
            let metadata = parse_p12_metadata(p12.clone(), password.clone())
                .await
                .unwrap();
            Self {
                certificate: GeneratedApiCertificateBundle {
                    certificate_id: format!("cert-{serial}"),
                    p12_base64: base64::engine::general_purpose::STANDARD.encode(p12),
                    p12_password: password,
                    metadata,
                },
                issued: StdMutex::new(Vec::new()),
                created: AtomicUsize::new(0),
            }
        }
    }

    impl TeamCertificateAuthority for FakeTeam {
        async fn list(&self) -> Result<Vec<apple_api::AppleCertificate>, ApiFailure> {
            Ok(self.issued.lock().unwrap().clone())
        }

        async fn create(&self) -> Result<GeneratedApiCertificateBundle, ApiFailure> {
            self.created.fetch_add(1, Ordering::SeqCst);
            self.issued
                .lock()
                .unwrap()
                .push(apple_api::AppleCertificate {
                    id: self.certificate.certificate_id.clone(),
                    attributes: apple_api::CertificateAttributes {
                        certificate_content: None,
                        serial_number: self.certificate.metadata.serial_number.clone(),
                        expiration_date: None,
                    },
                });
            Ok(self.certificate.clone())
        }

        async fn revoke(&self, certificate_id: &str) {
            self.issued
                .lock()
                .unwrap()
                .retain(|issued| issued.id != certificate_id);
        }
    }

    async fn settings(pool: &SqlitePool, pipeline_id: &str) -> IosSigningSettingsRow {
        load_ios_settings(pool, pipeline_id).await.unwrap().unwrap()
    }

    async fn obtain(
        pool: &SqlitePool,
        pipeline_id: &str,
        issuer_id: &str,
        team: &FakeTeam,
    ) -> GeneratedApiCertificateBundle {
        let settings = settings(pool, pipeline_id).await;
        obtain_team_certificate(
            pool,
            &KEY,
            &settings,
            "u1",
            issuer_id,
            team,
            &mut Vec::new(),
        )
        .await
        .unwrap()
    }

    async fn ios_pool() -> SqlitePool {
        let pool = signing_pool().await;
        sqlx::raw_sql("INSERT INTO users VALUES ('u1'); INSERT INTO pipelines VALUES ('pl3');")
            .execute(&pool)
            .await
            .unwrap();
        insert_shared_key(&pool, &KEY, "team").await;
        pool
    }

    /// Nothing can change these settings any more, but a pipeline saved with
    /// them keeps signing its builds.
    #[tokio::test]
    async fn a_pipeline_saved_with_files_from_apple_still_signs_its_builds() {
        let pool = ios_pool().await;
        sqlx::raw_sql(
            "CREATE TABLE IF NOT EXISTS builds (id TEXT PRIMARY KEY, config_snapshot TEXT); \
             INSERT INTO builds (id, config_snapshot) VALUES ('b1', '{}');",
        )
        .execute(&pool)
        .await
        .unwrap();
        insert_signing(&pool, &KEY, "pl1", None).await;
        let (p12, password) = test_p12("77");
        let p12 = base64::engine::general_purpose::STANDARD.encode(p12);
        let enc = |value: &str| crypto::encrypt(value, &KEY).unwrap();
        sqlx::query(
            "UPDATE pipeline_ios_signing_settings SET team_id = 'TEAM123456', \
             bundle_ids_json = '[\"com.coin\"]', p12_filename = 'dist.p12', \
             p12_encrypted = ?1, p12_password_encrypted = ?2 WHERE pipeline_id = 'pl1'",
        )
        .bind(enc(&p12))
        .bind(enc(&password))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO pipeline_ios_provisioning_profiles \
             (id, pipeline_id, bundle_id, profile_filename, profile_encrypted, created_at, updated_at) \
             VALUES ('pp1', 'pl1', 'com.coin', 'coin.mobileprovision', ?1, 0, 0)",
        )
        .bind(enc("UFJPRg=="))
        .execute(&pool)
        .await
        .unwrap();

        let bundle = job_ios_signing(&pool, &KEY, "pl1", "b1")
            .await
            .unwrap()
            .bundle
            .expect("the build gets the pipeline's own files");
        assert_eq!(bundle.mode, IosSigningMode::Api);
        assert_eq!(bundle.team_id, "TEAM123456");
        assert_eq!(bundle.p12_base64, p12);
        assert_eq!(bundle.provisioning_profiles.len(), 1);
        assert_eq!(bundle.provisioning_profiles[0].profile_base64, "UFJPRg==");
    }

    #[tokio::test]
    async fn pipelines_sharing_a_key_share_one_distribution_certificate() {
        let pool = ios_pool().await;
        insert_signing(&pool, &KEY, "pl1", Some("team")).await;
        insert_signing(&pool, &KEY, "pl2", Some("team")).await;
        let team = FakeTeam::new("A1B2C3").await;

        let (first, second) = tokio::join!(
            obtain(&pool, "pl1", "shared-issuer", &team),
            obtain(&pool, "pl2", "shared-issuer", &team),
        );

        assert_eq!(team.created.load(Ordering::SeqCst), 1);
        assert_eq!(first.certificate_id, second.certificate_id);
        for pipeline_id in ["pl1", "pl2"] {
            let stored = settings(&pool, pipeline_id).await;
            assert_eq!(
                stored.p12_filename.as_deref(),
                Some("ios-distribution-api.p12")
            );
            let p12 = crypto::decrypt(stored.p12_encrypted.as_deref().unwrap(), &KEY).unwrap();
            assert_eq!(p12, team.certificate.p12_base64);
            assert!(stored.p12_password_encrypted.is_some());
        }
    }

    #[tokio::test]
    async fn a_certificate_is_not_reused_across_teams_or_once_apple_drops_it() {
        let pool = ios_pool().await;
        insert_signing(&pool, &KEY, "pl1", Some("team")).await;
        insert_signing(&pool, &KEY, "pl2", None).await;
        insert_signing(&pool, &KEY, "pl3", Some("team")).await;
        let team = FakeTeam::new("D4E5F6").await;

        obtain(&pool, "pl1", "shared-issuer", &team).await;
        // pl2 signs with its own key for another team.
        obtain(&pool, "pl2", "own-issuer", &team).await;
        assert_eq!(team.created.load(Ordering::SeqCst), 2);

        // A certificate revoked in Apple's portal is not handed out again.
        team.issued.lock().unwrap().clear();
        obtain(&pool, "pl3", "shared-issuer", &team).await;
        assert_eq!(team.created.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_expired_certificate_of_the_team_is_not_reused() {
        let pool = ios_pool().await;
        insert_signing(&pool, &KEY, "pl1", Some("team")).await;
        insert_signing(&pool, &KEY, "pl2", Some("team")).await;
        // Apple still lists it.
        let team = FakeTeam::issuing(expired_p12("E1E2E3"), "E1E2E3").await;
        obtain(&pool, "pl1", "shared-issuer", &team).await;
        obtain(&pool, "pl2", "shared-issuer", &team).await;
        assert_eq!(team.created.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn only_an_expired_certificate_that_oore_made_is_thrown_away() {
        let inspect = async |mode, (p12, password): (Vec<u8>, String)| {
            let mut warnings = Vec::new();
            let p12 = Some(encode_b64(&p12));
            let kept = inspect_stored_p12("pl1", mode, p12, Some(password), &mut warnings)
                .await
                .unwrap()
                .p12_base64
                .is_some();
            (kept, warnings.join("\n"))
        };
        let (kept, warnings) = inspect(IosSigningMode::Api, expired_p12("E4E5E6")).await;
        assert!(!kept);
        assert!(warnings.contains("has expired"), "{warnings}");
        let (kept, _) = inspect(IosSigningMode::Api, test_p12("E4E5E6")).await;
        assert!(kept);
        // Nobody but the owner can bring back one they uploaded.
        let (kept, _) = inspect(IosSigningMode::Hybrid, expired_p12("E4E5E6")).await;
        assert!(kept);
    }

    #[test]
    fn reads_the_dates_apple_writes() {
        for date in [
            "2027-05-01T15:18:38Z",
            "2027-05-01T15:18:38.000+0000",
            "2027-05-01T15:18:38.000+00:00",
        ] {
            assert_eq!(parse_rfc3339_ts(date), Some(1_809_184_718), "{date}");
        }
    }

    #[tokio::test]
    async fn a_certificate_that_cannot_be_stored_is_revoked() {
        let pool = ios_pool().await;
        insert_signing(&pool, &KEY, "pl1", Some("team")).await;
        let team = FakeTeam::new("C0FFEE").await;
        let settings = settings(&pool, "pl1").await;
        sqlx::raw_sql(
            "CREATE TRIGGER refuse BEFORE UPDATE ON pipeline_ios_signing_settings \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let stored = obtain_team_certificate(
            &pool,
            &KEY,
            &settings,
            "u1",
            "shared-issuer",
            &team,
            &mut Vec::new(),
        )
        .await;
        assert!(stored.is_err());
        assert_eq!(team.created.load(Ordering::SeqCst), 1);
        assert!(team.issued.lock().unwrap().is_empty());
    }

    fn profile_plist(extra: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AppIDName</key>
	<string>Kite</string>
	<key>CreationDate</key>
	<date>2026-01-02T03:04:05Z</date>
	<key>TimeToLive</key>
	<integer>364</integer>
	<key>DeveloperCertificates</key>
	<array>
		<data>
		MIIC
		</data>
	</array>
	<key>ExpirationDate</key>
	<date>2027-01-01T00:00:00Z</date>
	<key>Name</key>
	<string>Kite Profile</string>
	<key>TeamIdentifier</key>
	<array>
		<string>TEAM123456</string>
	</array>
	<key>UUID</key>
	<string>11111111-2222-3333-4444-555555555555</string>
	{extra}
</dict>
</plist>"#
        )
    }

    fn entitlements(get_task_allow: bool) -> String {
        format!(
            "<key>Entitlements</key><dict>\
             <key>application-identifier</key><string>TEAM123456.com.example.kite</string>\
             <key>keychain-access-groups</key><array><string>TEAM123456.*</string></array>\
             <key>get-task-allow</key><{get_task_allow}/></dict>"
        )
    }

    #[test]
    fn a_profile_with_dates_and_certificates_is_read() {
        let plist = profile_plist(&entitlements(false));
        let profile = ParsedProvisioningProfile::from_plist(plist.as_bytes()).unwrap();
        assert_eq!(profile.bundle_id, "com.example.kite");
        assert_eq!(profile.profile_name.as_deref(), Some("Kite Profile"));
        assert_eq!(
            profile.profile_uuid.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(profile.team_id.as_deref(), Some("TEAM123456"));
        assert_eq!(profile.expires_at, Some(1_798_761_600));

        assert!(ParsedProvisioningProfile::from_plist(profile_plist("").as_bytes()).is_err());
    }

    #[test]
    fn profile_distribution_is_read_from_the_plist() {
        const DEVICES: &str =
            "<key>ProvisionedDevices</key><array><string>00008110-000A</string></array>";
        for (extra, expected) in [
            (entitlements(false), ProfileDistribution::AppStore),
            (
                format!("{DEVICES}{}", entitlements(false)),
                ProfileDistribution::AdHoc,
            ),
            (
                format!("{DEVICES}{}", entitlements(true)),
                ProfileDistribution::Development,
            ),
            (
                format!(
                    "<key>ProvisionsAllDevices</key><true/>{}",
                    entitlements(false)
                ),
                ProfileDistribution::Enterprise,
            ),
        ] {
            let plist = profile_plist(&extra);
            let profile = ParsedProvisioningProfile::from_plist(plist.as_bytes()).unwrap();
            assert_eq!(profile.distribution, expected);
        }
    }

    #[test]
    fn generated_profile_names_differ_by_export_method() {
        let ad_hoc = profile_name_for_bundle("com.example.app", IosExportMethod::AdHoc);
        let app_store = profile_name_for_bundle("com.example.app", IosExportMethod::AppStore);
        assert!(ad_hoc.starts_with("oore-adhoc-"));
        assert!(app_store.starts_with("oore-appstore-"));
    }
}
