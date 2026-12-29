//! Exit codes shared by every command. `reference/cli/exit-codes` in the docs
//! lists them; keep the two in step.

/// The command did what was asked.
pub const OK: u8 = 0;
/// The command failed, or the build it followed did not succeed.
pub const FAILED: u8 = 1;
/// Blocked until a person acts: readiness blocked, waiting for approval.
pub const BLOCKED: u8 = 2;
/// The store blocked, rejected or failed the release.
pub const STORE_REFUSED: u8 = 3;
/// Not signed in, or not allowed (HTTP 401 or 403).
pub const NOT_ALLOWED: u8 = 4;
/// The thing named does not exist (HTTP 404).
pub const NOT_FOUND: u8 = 5;
/// The command line was wrong. Clap's own default, 2, means "blocked" here.
pub const USAGE: u8 = 64;
