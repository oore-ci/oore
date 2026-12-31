use crate::util::{ApiFailure, bad_gateway, conflict, log_internal_err, now_unix};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use oore_contract::IosExportMethod;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tracing::{error, warn};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct AppleApiCredentials {
    pub key_id: String,
    pub issuer_id: String,
    pub private_key_pem: String,
}

/// One App Store Connect object, in the API's shape.
#[derive(Debug, Clone, Deserialize)]
pub struct Resource<T> {
    pub id: String,
    pub attributes: T,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceAttributes {
    pub name: String,
    pub udid: String,
    pub platform: String,
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BundleIdAttributes {
    pub identifier: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CertificateAttributes {
    pub certificate_content: Option<String>,
    pub serial_number: Option<String>,
    pub expiration_date: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileAttributes {
    pub name: String,
    pub uuid: Option<String>,
    pub expiration_date: Option<String>,
    pub profile_content: Option<String>,
}

pub type AppleDevice = Resource<DeviceAttributes>;
pub type AppleBundleId = Resource<BundleIdAttributes>;
pub type AppleCertificate = Resource<CertificateAttributes>;
pub type AppleProfile = Resource<ProfileAttributes>;

#[derive(Serialize)]
struct AppleJwtClaims {
    iss: String,
    iat: i64,
    exp: i64,
    aud: &'static str,
}

#[derive(Debug, Deserialize)]
struct AppleApiListResponse<T> {
    data: Vec<T>,
    #[serde(default)]
    links: AppleApiPageLinks,
}

#[derive(Debug, Default, Deserialize)]
struct AppleApiPageLinks {
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AppleApiDataResponse<T> {
    data: T,
}

#[derive(Debug, Deserialize)]
struct AppleApiErrorEnvelope {
    errors: Vec<AppleApiError>,
}

#[derive(Debug, Deserialize)]
struct AppleApiError {
    code: Option<String>,
    detail: Option<String>,
    title: Option<String>,
}

pub(crate) fn endpoint(path: &str) -> String {
    let origin = oore_contract::service_urls::Service::AppStoreConnect
        .origin("https://api.appstoreconnect.apple.com");
    format!("{origin}{path}")
}

pub(crate) fn generate_app_store_connect_jwt(
    creds: &AppleApiCredentials,
) -> Result<String, ApiFailure> {
    let now = now_unix();
    let claims = AppleJwtClaims {
        iss: creds.issuer_id.clone(),
        iat: now - 60,
        exp: now + (15 * 60),
        aud: "appstoreconnect-v1",
    };

    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(creds.key_id.clone());

    let key = EncodingKey::from_ec_pem(creds.private_key_pem.as_bytes()).map_err(
        log_internal_err("key_error", "Invalid App Store Connect API private key"),
    )?;

    jsonwebtoken::encode(&header, &claims, &key).map_err(log_internal_err(
        "jwt_error",
        "Failed to generate App Store Connect token",
    ))
}

pub(crate) fn parse_apple_error(body: &str) -> String {
    let parsed: Result<AppleApiErrorEnvelope, _> = serde_json::from_str(body);
    match parsed {
        Ok(payload) => {
            if let Some(first) = payload.errors.first() {
                let code = first.code.as_deref().unwrap_or("unknown");
                let detail = first
                    .detail
                    .as_deref()
                    .or(first.title.as_deref())
                    .unwrap_or("Apple API request failed");
                let associated = associated_error_details(body);
                if associated.is_empty() {
                    format!("{code}: {detail}")
                } else {
                    // One line per reason, so the release page lists them.
                    format!("{code}: {detail}\n- {}", associated.join("\n- "))
                }
            } else {
                "Apple API request failed".to_string()
            }
        }
        Err(_) => "Apple API request failed".to_string(),
    }
}

/// The reasons behind an App Store Connect 409, such as each missing field
/// that stops a review submission. Apple puts them under
/// `errors[].meta.associatedErrors`, keyed by the resource each one is about.
fn associated_error_details(body: &str) -> Vec<String> {
    const MAX_DETAILS: usize = 10;
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let mut details: Vec<String> = Vec::new();
    for error in payload["errors"].as_array().into_iter().flatten() {
        let Some(groups) = error
            .pointer("/meta/associatedErrors")
            .and_then(|v| v.as_object())
        else {
            continue;
        };
        for associated in groups.values().filter_map(|v| v.as_array()).flatten() {
            let text = associated["detail"]
                .as_str()
                .or_else(|| associated["title"].as_str())
                .map(str::trim)
                .filter(|text| !text.is_empty());
            if let Some(text) = text
                && !details.iter().any(|known| known == text)
            {
                details.push(text.to_string());
            }
        }
    }
    let extra = details.len().saturating_sub(MAX_DETAILS);
    details.truncate(MAX_DETAILS);
    if extra > 0 {
        details.push(format!("(and {extra} more)"));
    }
    details
}

fn should_retry_profile_create_after_conflict(body: &str) -> bool {
    let parsed: Result<AppleApiErrorEnvelope, _> = serde_json::from_str(body);
    match parsed {
        Ok(payload) => payload.errors.iter().any(|entry| {
            let combined = format!(
                "{} {}",
                entry.title.as_deref().unwrap_or_default(),
                entry.detail.as_deref().unwrap_or_default()
            )
            .to_ascii_lowercase();
            combined.contains("profile")
                && combined.contains("name")
                && (combined.contains("already exists")
                    || combined.contains("duplicate")
                    || combined.contains("already in use"))
        }),
        Err(_) => false,
    }
}

fn map_upstream_error(scope: &str, status: reqwest::StatusCode, body: &str) -> ApiFailure {
    bad_gateway(
        "apple_api_error",
        format!("{scope} failed ({status}): {}", parse_apple_error(body)),
    )
}

/// Apple refuses a new distribution certificate once the team has its
/// maximum, which needs the user to free one in the developer portal.
fn certificate_limit_error(body: &str) -> ApiFailure {
    conflict(
        "certificate_limit",
        format!(
            "Apple would not create another distribution certificate ({}). The team may already have the most Apple allows. Revoke one it no longer uses in the Apple Developer portal, or use Hybrid mode with an existing certificate, then sync again.",
            parse_apple_error(body)
        ),
    )
}

/// How far this server's clock may be ahead of or behind Apple's before Apple
/// refuses its tokens: they are dated a minute back and last 15 minutes.
const CLOCK_AHEAD_SECS: i64 = 60;
const CLOCK_BEHIND_SECS: i64 = 15 * 60;

/// How a refusal starts to say that the clock is the reason.
pub(crate) const CLOCK_IS_OFF: &str = "This server's clock is ";

/// Why Apple refused a token that is right but for this server's clock. Apple
/// answers that as it does a wrong key.
pub(crate) fn clock_hint(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    now: i64,
) -> Option<String> {
    if status != reqwest::StatusCode::UNAUTHORIZED {
        return None;
    }
    let date = headers.get(reqwest::header::DATE)?.to_str().ok()?;
    let apples = chrono::DateTime::parse_from_rfc2822(date).ok()?.timestamp();
    let ahead = now - apples;
    let way = if ahead > CLOCK_AHEAD_SECS {
        "ahead"
    } else if -ahead >= CLOCK_BEHIND_SECS {
        "behind"
    } else {
        return None;
    };
    let minutes = (ahead.abs() + 59) / 60;
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    Some(format!(
        "{CLOCK_IS_OFF}{minutes} {unit} {way}, so Apple does not take its sign-in. Set the clock to update by itself, then try again."
    ))
}

async fn send(
    request: reqwest::RequestBuilder,
    jwt: &str,
    scope: &str,
) -> Result<reqwest::Response, ApiFailure> {
    request.bearer_auth(jwt).send().await.map_err(|e| {
        error!(error = %e, scope, "failed to reach App Store Connect");
        bad_gateway("apple_api_error", format!("{scope} did not reach Apple"))
    })
}

/// Reads an answer of `send`. Anything but success is Apple's refusal.
async fn read<T: DeserializeOwned>(
    response: reqwest::Response,
    scope: &str,
) -> Result<T, ApiFailure> {
    let status = response.status();
    if !status.is_success() {
        let clock = clock_hint(status, response.headers(), now_unix());
        let body = response.text().await.unwrap_or_default();
        let (code, mut error) = map_upstream_error(scope, status, &body);
        if let Some(clock) = clock {
            error.0.error = format!("{}\n{clock}", error.0.error);
        }
        return Err((code, error));
    }
    response.json().await.map_err(|e| {
        error!(error = %e, scope, "failed to read the App Store Connect response");
        bad_gateway("apple_api_error", format!("Invalid response from {scope}"))
    })
}

async fn call<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
    jwt: &str,
    scope: &str,
) -> Result<T, ApiFailure> {
    read(send(request, jwt, scope).await?, scope).await
}

pub async fn list_devices(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
) -> Result<Vec<AppleDevice>, ApiFailure> {
    let jwt = generate_app_store_connect_jwt(creds)?;
    let mut devices = Vec::new();
    let mut request = client.get(endpoint("/v1/devices")).query(&[
        ("limit", "200"),
        ("fields[devices]", "name,platform,udid,status,addedDate"),
    ]);
    loop {
        let payload: AppleApiListResponse<AppleDevice> =
            call(request, &jwt, "Apple device list").await?;
        devices.extend(payload.data);
        match payload.links.next {
            // The token goes along, so only to the address asked first.
            Some(next) if next.starts_with(&endpoint("/v1/devices")) => {
                request = client.get(next);
            }
            Some(_) => {
                return Err(bad_gateway(
                    "apple_api_error",
                    "Invalid next page from Apple device list",
                ));
            }
            None => return Ok(devices),
        }
    }
}

pub async fn register_device(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
    udid: &str,
    name: &str,
) -> Result<AppleDevice, ApiFailure> {
    let jwt = generate_app_store_connect_jwt(creds)?;
    let body = serde_json::json!({
        "data": {
            "type": "devices",
            "attributes": {
                "name": name,
                "udid": udid,
                // Also for an iPad. Apple takes IOS, MAC_OS and UNIVERSAL
                // (https://developer.apple.com/documentation/appstoreconnectapi/bundleidplatform).
                "platform": "IOS",
            }
        }
    });

    let payload: AppleApiDataResponse<_> = call(
        client.post(endpoint("/v1/devices")).json(&body),
        &jwt,
        "Apple device registration",
    )
    .await?;
    Ok(payload.data)
}

pub async fn list_bundle_ids(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
    bundle_identifiers: &[String],
) -> Result<Vec<AppleBundleId>, ApiFailure> {
    let jwt = generate_app_store_connect_jwt(creds)?;
    let mut req = client.get(endpoint("/v1/bundleIds")).query(&[
        ("limit", "200"),
        ("fields[bundleIds]", "identifier,name,platform"),
        // Apps that run on both an iPhone and a Mac have a universal one.
        ("filter[platform]", "IOS,UNIVERSAL"),
    ]);

    if !bundle_identifiers.is_empty() {
        req = req.query(&[("filter[identifier]", bundle_identifiers.join(","))]);
    }

    let payload: AppleApiListResponse<_> =
        call(req, &jwt, "Apple bundle identifier lookup").await?;
    Ok(payload.data)
}

pub async fn list_distribution_certificates(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
) -> Result<Vec<AppleCertificate>, ApiFailure> {
    let jwt = generate_app_store_connect_jwt(creds)?;
    let request = client.get(endpoint("/v1/certificates")).query(&[
        ("limit", "200"),
        // Apple may return modern "DISTRIBUTION" and legacy "IOS_DISTRIBUTION".
        ("filter[certificateType]", "DISTRIBUTION,IOS_DISTRIBUTION"),
        (
            "fields[certificates]",
            "certificateType,serialNumber,expirationDate,certificateContent,activated",
        ),
    ]);
    let payload: AppleApiListResponse<_> = call(request, &jwt, "Apple certificate list").await?;
    Ok(payload.data)
}

pub async fn create_distribution_certificate(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
    csr_content: &str,
) -> Result<AppleCertificate, ApiFailure> {
    enum Failed {
        /// Apple said no to this type, so no certificate was made.
        Rejected(ApiFailure),
        /// The limit is reached, or Apple may have made the certificate
        /// without its answer arriving. Asking again could make a second one.
        Stop(ApiFailure),
    }

    async fn create_certificate_with_type(
        client: &reqwest::Client,
        jwt: &str,
        csr_content: &str,
        certificate_type: &str,
    ) -> Result<AppleCertificate, Failed> {
        let body = serde_json::json!({
            "data": {
                "type": "certificates",
                "attributes": {
                    "certificateType": certificate_type,
                    "csrContent": csr_content,
                }
            }
        });

        let scope = "Apple certificate creation";
        let request = client.post(endpoint("/v1/certificates")).json(&body);
        let response = send(request, jwt, scope).await.map_err(Failed::Stop)?;
        let status = response.status();
        if status == reqwest::StatusCode::CONFLICT {
            let body = response.text().await.unwrap_or_default();
            return Err(Failed::Stop(certificate_limit_error(&body)));
        }
        read::<AppleApiDataResponse<_>>(response, scope)
            .await
            .map(|payload| payload.data)
            .map_err(|error| {
                if status.is_client_error() {
                    Failed::Rejected(error)
                } else {
                    Failed::Stop(error)
                }
            })
    }

    let jwt = generate_app_store_connect_jwt(creds)?;
    match create_certificate_with_type(client, &jwt, csr_content, "DISTRIBUTION").await {
        Ok(record) => return Ok(record),
        Err(Failed::Stop(error)) => return Err(error),
        Err(Failed::Rejected(_)) => {}
    }
    create_certificate_with_type(client, &jwt, csr_content, "IOS_DISTRIBUTION")
        .await
        .map_err(|(Failed::Rejected(error) | Failed::Stop(error))| error)
}

/// Revoke a certificate, which frees its place in the team's limit.
pub async fn revoke_certificate(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
    certificate_id: &str,
) -> Result<(), ApiFailure> {
    let jwt = generate_app_store_connect_jwt(creds)?;
    let scope = "Apple certificate revocation";
    let request = client.delete(endpoint(&format!(
        "/v1/certificates/{}",
        urlencoding::encode(certificate_id)
    )));
    let response = send(request, &jwt, scope).await?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(map_upstream_error(scope, status, &body));
    }
    Ok(())
}

/// App Store Connect `profileType` for the profiles a pipeline exports with.
pub fn profile_type_for_export(export_method: IosExportMethod) -> &'static str {
    match export_method {
        IosExportMethod::AdHoc => "IOS_APP_ADHOC",
        IosExportMethod::AppStore => "IOS_APP_STORE",
    }
}

pub async fn create_profile(
    client: &reqwest::Client,
    creds: &AppleApiCredentials,
    profile_type: &str,
    profile_name: &str,
    bundle_id_id: &str,
    certificate_ids: &[String],
    device_ids: &[String],
) -> Result<AppleProfile, ApiFailure> {
    let jwt = generate_app_store_connect_jwt(creds)?;

    let device_data: Vec<serde_json::Value> = device_ids
        .iter()
        .map(|id| serde_json::json!({ "type": "devices", "id": id }))
        .collect();
    let certificate_data: Vec<serde_json::Value> = certificate_ids
        .iter()
        .map(|id| serde_json::json!({ "type": "certificates", "id": id }))
        .collect();

    let mut relationships = serde_json::Map::new();
    relationships.insert(
        "bundleId".to_string(),
        serde_json::json!({ "data": { "type": "bundleIds", "id": bundle_id_id } }),
    );
    relationships.insert(
        "certificates".to_string(),
        serde_json::json!({ "data": certificate_data }),
    );
    if !device_data.is_empty() {
        relationships.insert(
            "devices".to_string(),
            serde_json::json!({ "data": device_data }),
        );
    }

    let mut body = serde_json::json!({
        "data": {
            "type": "profiles",
            "attributes": {
                "name": profile_name,
                "profileType": profile_type
            },
            "relationships": relationships
        }
    });

    let scope = "Apple profile creation";
    let create = |body: &serde_json::Value| client.post(endpoint("/v1/profiles")).json(body);
    let mut response = send(create(&body), &jwt, scope).await?;
    if response.status() == reqwest::StatusCode::CONFLICT {
        let status = response.status();
        let answer = response.text().await.unwrap_or_default();
        if !should_retry_profile_create_after_conflict(&answer) {
            return Err(map_upstream_error(scope, status, &answer));
        }
        warn!(
            profile_name = %profile_name,
            response = %answer,
            "Apple profile creation returned 409 Conflict; retrying with a unique name"
        );
        body["data"]["attributes"]["name"] =
            serde_json::Value::String(format!("oore-{}", Uuid::new_v4()));
        response = send(create(&body), &jwt, scope).await?;
    }
    let payload: AppleApiDataResponse<_> = read(response, scope).await?;
    Ok(payload.data)
}

#[cfg(test)]
mod apple_error_tests {
    use super::parse_apple_error;

    #[test]
    fn review_submission_conflicts_list_what_is_missing() {
        let body = r#"{"errors":[{"status":"409","code":"STATE_ERROR.ENTITY_STATE_INVALID","title":"appStoreVersions with id '123' cannot be submitted for review","detail":"This resource cannot be reviewed, please check associated errors to see why.","meta":{"associatedErrors":{"/v1/appStoreVersions/123":[{"code":"ENTITY_ERROR.ATTRIBUTE.REQUIRED","detail":"You must provide a value for the attribute 'whatsNew' with this request"}],"/v1/appScreenshotSets/9":[{"code":"ENTITY_ERROR.RELATIONSHIP.REQUIRED","detail":"You must upload screenshots for 6.9-inch iPhone displays."},{"code":"ENTITY_ERROR.RELATIONSHIP.REQUIRED","detail":"You must upload screenshots for 6.9-inch iPhone displays."}]}}}]}"#;
        let message = parse_apple_error(body);
        assert!(
            message.starts_with(
                "STATE_ERROR.ENTITY_STATE_INVALID: This resource cannot be reviewed, please check associated errors to see why."
            ),
            "{message}"
        );
        assert!(
            message.contains("\n- You must provide a value for the attribute 'whatsNew'"),
            "{message}"
        );
        assert_eq!(
            message.matches("6.9-inch iPhone displays").count(),
            1,
            "{message}"
        );
    }

    #[test]
    fn plain_errors_are_unchanged() {
        let body = r#"{"errors":[{"code":"NOT_AUTHORIZED","detail":"Provide a properly configured and signed bearer token"}]}"#;
        assert_eq!(
            parse_apple_error(body),
            "NOT_AUTHORIZED: Provide a properly configured and signed bearer token"
        );
    }

    #[test]
    fn a_refused_token_names_the_clock_only_when_it_is_off() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("date", "Thu, 31 Dec 2026 12:00:00 GMT".parse().unwrap());
        let apples = 1_798_718_400;
        let hint = |status, off| super::clock_hint(status, &headers, apples + off);
        let refused = reqwest::StatusCode::UNAUTHORIZED;
        for close in [0, 60, -60, -899] {
            assert_eq!(hint(refused, close), None, "{close}");
        }
        assert!(
            hint(refused, 600)
                .unwrap()
                .starts_with("This server's clock is 10 minutes ahead")
        );
        assert!(
            hint(refused, -3600)
                .unwrap()
                .starts_with("This server's clock is 60 minutes behind")
        );
        assert_eq!(hint(reqwest::StatusCode::FORBIDDEN, 3600), None);
        assert_eq!(
            super::clock_hint(refused, &Default::default(), apples),
            None
        );
    }
}
