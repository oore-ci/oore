//! A stand-in for `xcrun`, for the day the runner's own upload can run in a
//! test: a shell script a test writes into the runner's `tools_dir`
//! (`harness::Runner::tools_dir`, first on the runner's `PATH`).
//!
//! It plays `xcrun altool --upload-app` and `--validate-app` the way the
//! runner calls them (`crates/oore-runner/src/app_store_upload.rs`
//! `altool_args`): it wants the key file altool would read from
//! `API_PRIVATE_KEYS_DIR`, posts what it was asked to upload to the Apple
//! stand-in's `/stand-in/altool/…` route with `curl`, prints the JSON altool
//! would print and exits as altool would.
//!
//! The "IPA" it uploads is a text file from [`stand_in_ipa`], not a real
//! archive: the script has no way to read an Info.plist out of a zip.
//!
//! `real_upload` runs the real runner with it.

use std::fs;
use std::path::{Path, PathBuf};

use oore_fakes::apple::Apple;

use crate::runner::Ipa;

/// The script, but for the stand-in's address.
const SCRIPT: &str = r##"#!/bin/sh
# Stand-in for xcrun, written by a test. Plays `altool` against the App
# Store Connect stand-in at STAND_IN. Not Apple's tool.
set -u
STAND_IN='@STAND_IN@'

refuse() {
    echo "xcrun stand-in: $*" >&2
    exit 64
}

# What altool prints when it fails before reaching Apple.
fail() {
    printf '{"tool-version":"stand-in","tool-path":"/stand-in/altool","os-version":"stand-in","product-errors":[{"message":"%s","userInfo":{"NSLocalizedDescription":"%s","NSLocalizedFailureReason":"%s"},"code":%s}]}\n' "$1" "$1" "$2" "$3"
    exit 1
}

[ "${1:-}" = altool ] || refuse "only altool is played, not: $*"
shift

action=''
file=''
key=''
issuer=''
format=''
while [ $# -gt 0 ]; do
    case "$1" in
        --upload-app) action=upload ;;
        --validate-app) action=validate ;;
        --type) shift ;;
        --file | -f) file=${2:-}; shift ;;
        --apiKey) key=${2:-}; shift ;;
        --apiIssuer) issuer=${2:-}; shift ;;
        --output-format) format=${2:-}; shift ;;
        *) refuse "this altool option is not played: $1" ;;
    esac
    shift
done
[ -n "$action" ] || refuse "altool needs --upload-app or --validate-app"
[ "$format" = json ] || refuse "altool is only played with --output-format json"
[ -n "$key" ] && [ -n "$issuer" ] || refuse "altool needs --apiKey and --apiIssuer"

[ -f "$file" ] || fail "Unable to process the app" "File does not exist at path: $file" -43
key_file="${API_PRIVATE_KEYS_DIR:-}/AuthKey_$key.p8"
if [ -z "${API_PRIVATE_KEYS_DIR:-}" ] || ! grep -q 'PRIVATE KEY' "$key_file" 2>/dev/null; then
    fail "Failed to load AuthKey file." "The file 'AuthKey_$key.p8' could not be found in API_PRIVATE_KEYS_DIR." -43
fi

# One `name=value` line of the stand-in IPA.
field() {
    sed -n "s/^$1=//p" "$file" | head -n 1
}
bundle_id=$(field bundle_id)
version=$(field version)
build_number=$(field build_number)
[ -n "$bundle_id" ] && [ -n "$version" ] && [ -n "$build_number" ] \
    || refuse "$file is not a stand-in IPA (bundle_id=, version= and build_number= lines)"
case "$bundle_id$version$build_number$key$issuer$file" in
    *\"* | *\\*) refuse "quotes and backslashes are not played" ;;
esac

work=$(mktemp -d) || refuse "no temporary folder"
trap 'rm -rf "$work"' EXIT
body=$(printf '{"bundle_id":"%s","version":"%s","build_number":"%s","key_id":"%s","issuer_id":"%s","file":"%s"}' \
    "$bundle_id" "$version" "$build_number" "$key" "$issuer" "${file##*/}")
if ! curl --silent --show-error --max-time 60 --noproxy '127.0.0.1,localhost,::1' \
    --request POST --header 'content-type: application/json' --data-binary "$body" \
    --dump-header "$work/headers" --output "$work/answer" \
    "$STAND_IN/stand-in/altool/$action"; then
    fail "The request could not be sent." "The App Store Connect stand-in at $STAND_IN did not answer." -1009
fi
code=$(tr -d '\r' <"$work/headers" | sed -n 's/^[Xx]-[Aa]ltool-[Ee]xit-[Cc]ode: *\([0-9][0-9]*\)$/\1/p' | head -n 1)
[ -n "$code" ] || refuse "the stand-in did not say how altool ends: $(cat "$work/answer")"
cat "$work/answer"
echo
exit "$code"
"##;

/// Writes an executable script through a child process. Written from here,
/// the file is open for writing in this process for a moment, and a test on
/// another thread that starts a program in that moment hands the open file to
/// it. Running the script then fails with "Text file busy".
fn write_script(path: &std::path::Path, body: &str) {
    use std::io::Write as _;
    let mut writer = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("start a shell to write the script");
    let mut stdin = writer.stdin.take().expect("the shell's input");
    stdin
        .write_all(body.as_bytes())
        .expect("send the script to the shell");
    drop(stdin);
    assert!(writer.wait().expect("wait for the shell").success());
}

/// Writes the stand-in `xcrun` into `tools_dir`, talking to `apple`.
/// Returns the script's path.
pub fn write_fake_xcrun(tools_dir: &Path, apple: &Apple) -> PathBuf {
    fs::create_dir_all(tools_dir).expect("create the tools folder");
    let path = tools_dir.join("xcrun");
    write_script(&path, &SCRIPT.replace("@STAND_IN@", &apple.served.url));
    path
}

/// What a test's build step writes as its `.ipa` for the stand-in `xcrun`.
pub fn stand_in_ipa(ipa: &Ipa) -> String {
    format!(
        "stand-in IPA\nbundle_id={}\nversion={}\nbuild_number={}\n",
        ipa.bundle_id, ipa.version, ipa.build_number
    )
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Output};

    use oore_fakes::apple::{ApiKey, Role};
    use serde_json::Value;

    use super::*;
    use crate::stage::{BUNDLE_ID, ISSUER_ID, KEY_ID};

    /// Apple with one app and a key, and a folder laid out as the runner
    /// lays it out: the script, the IPA and the key file.
    struct Bench {
        apple: Apple,
        app: String,
        key: ApiKey,
        dir: tempfile::TempDir,
        xcrun: PathBuf,
    }

    impl Bench {
        async fn start() -> Self {
            let apple = Apple::start().await;
            let app = apple.add_app(BUNDLE_ID, "Whole Release");
            let key = apple.add_key(KEY_ID, ISSUER_ID, Role::Admin);
            let dir = tempfile::tempdir().expect("a folder");
            let xcrun = write_fake_xcrun(&dir.path().join("tools"), &apple);
            let keys = dir.path().join("private_keys");
            fs::create_dir_all(&keys).expect("the key folder");
            fs::write(
                keys.join(format!("AuthKey_{KEY_ID}.p8")),
                key.private_key_pem.as_bytes(),
            )
            .expect("the key file");
            Self {
                apple,
                app,
                key,
                dir,
                xcrun,
            }
        }

        fn ipa(&self, version: &str, build_number: &str) -> PathBuf {
            let path = self.dir.path().join(format!("Runner-{build_number}.ipa"));
            let ipa = Ipa::new(BUNDLE_ID, version, build_number);
            fs::write(&path, stand_in_ipa(&ipa)).expect("the IPA");
            path
        }

        /// Runs the script with the arguments and environment the runner
        /// gives `xcrun` (`altool_args`, `run_altool`).
        async fn altool(&self, action: &str, ipa: &Path) -> (Output, Value) {
            let mut command = Command::new(&self.xcrun);
            command
                .args(["altool", action, "--type", "ios", "--file"])
                .arg(ipa)
                .args(["--apiKey", &self.key.key_id])
                .args(["--apiIssuer", &self.key.issuer_id])
                .args(["--output-format", "json"])
                .env("API_PRIVATE_KEYS_DIR", self.dir.path().join("private_keys"));
            let output = tokio::task::spawn_blocking(move || command.output())
                .await
                .expect("the script ran")
                .expect("start the script");
            let printed = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
            (output, printed)
        }
    }

    /// Apple's reason in altool's JSON.
    fn reason(printed: &Value) -> &str {
        printed["product-errors"][0]["userInfo"]["NSLocalizedFailureReason"]
            .as_str()
            .unwrap_or_default()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fake_xcrun_uploads_an_ipa_and_prints_what_altool_prints() {
        let bench = Bench::start().await;
        let ipa = bench.ipa("1.1.0", "7");

        let (output, printed) = bench.altool("--upload-app", &ipa).await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            printed["success-message"],
            "No errors uploading 'Runner-7.ipa'."
        );
        let build = bench
            .apple
            .find_build(&bench.app, "1.1.0", "7")
            .expect("Apple has the build");
        let build = bench.apple.resource("builds", &build).expect("the build");
        assert_eq!(build["attributes"]["processingState"], "PROCESSING");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fake_xcrun_validates_without_uploading() {
        let bench = Bench::start().await;
        let ipa = bench.ipa("1.1.0", "7");
        let (output, printed) = bench.altool("--validate-app", &ipa).await;
        assert!(output.status.success(), "{output:?}");
        assert!(printed["success-message"].is_string(), "{printed}");
        assert!(bench.apple.resources("builds").is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fake_xcrun_fails_like_altool_on_a_build_number_apple_has() {
        let bench = Bench::start().await;
        let ipa = bench.ipa("1.1.0", "7");
        assert!(bench.altool("--upload-app", &ipa).await.0.status.success());

        let (output, printed) = bench.altool("--upload-app", &ipa).await;
        assert_eq!(output.status.code(), Some(1));
        assert!(
            reason(&printed).contains("bundle version must be higher"),
            "{printed}"
        );
        assert_eq!(bench.apple.resources("builds").len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fake_xcrun_fails_like_altool_on_a_revoked_key() {
        let bench = Bench::start().await;
        bench.apple.revoke_key(KEY_ID);
        let (output, printed) = bench.altool("--upload-app", &bench.ipa("1.1.0", "7")).await;
        assert_eq!(output.status.code(), Some(1));
        assert!(
            printed["product-errors"][0].to_string().contains("401"),
            "{printed}"
        );
        assert!(bench.apple.resources("builds").is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fake_xcrun_wants_the_key_file_altool_would_read() {
        let bench = Bench::start().await;
        fs::remove_file(
            bench
                .dir
                .path()
                .join("private_keys")
                .join(format!("AuthKey_{KEY_ID}.p8")),
        )
        .expect("remove the key file");
        bench.apple.served.shared.requests.clear();

        let (output, printed) = bench.altool("--upload-app", &bench.ipa("1.1.0", "7")).await;
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            printed["product-errors"][0]["message"],
            "Failed to load AuthKey file."
        );
        assert_eq!(bench.apple.served.shared.requests.all().len(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fake_xcrun_refuses_what_it_does_not_play() {
        let bench = Bench::start().await;
        let xcrun = bench.xcrun.clone();
        let output = tokio::task::spawn_blocking(move || {
            Command::new(xcrun).args(["simctl", "list"]).output()
        })
        .await
        .expect("the script ran")
        .expect("start the script");
        assert_eq!(output.status.code(), Some(64));
        assert!(String::from_utf8_lossy(&output.stderr).contains("only altool is played"));
    }
}
