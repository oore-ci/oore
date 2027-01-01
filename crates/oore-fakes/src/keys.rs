//! Fixed keys for tests. They guard nothing: each exists only so that Oore
//! signs with a real key and a stand-in checks a real signature.

/// The private key of [`GOOGLE_SERVICE_ACCOUNT_PUBLIC`], as PKCS#8 PEM.
pub const GOOGLE_SERVICE_ACCOUNT_PRIVATE: &str = include_str!("keys/google_service_account.pem");
pub const GOOGLE_SERVICE_ACCOUNT_PUBLIC: &str = include_str!("keys/google_service_account.pub.pem");

/// The private key of [`APPLE_API_KEY_PUBLIC`]: a P-256 `.p8` as Apple issues.
pub const APPLE_API_KEY_PRIVATE: &str = include_str!("keys/apple_api_key.pem");
pub const APPLE_API_KEY_PUBLIC: &str = include_str!("keys/apple_api_key.pub.pem");

/// The private key of [`GITHUB_APP_PUBLIC`], as PKCS#8 PEM.
pub const GITHUB_APP_PRIVATE: &str = include_str!("keys/github_app.pem");
pub const GITHUB_APP_PUBLIC: &str = include_str!("keys/github_app.pub.pem");
