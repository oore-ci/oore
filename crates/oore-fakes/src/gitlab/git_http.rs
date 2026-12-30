//! Git over HTTPS: what `git clone` and `git fetch` ask a GitLab host.
//!
//! The two requests of Git's smart HTTP protocol for reading
//! (<https://git-scm.com/docs/http-protocol>) are answered by the real
//! `git upload-pack`, run on a copy of the project's repository written to
//! a folder for the length of one request.
//!
//! Who may read follows GitLab's token pages. The token is the password of
//! HTTP Basic and the user name is "any non-blank value", which "GitLab
//! does not validate"; "to clone, fetch, and pull, use a token with the
//! `read_repository` scope", which `api` includes
//! (<https://docs.gitlab.com/user/profile/personal_access_tokens/>). For an
//! OAuth token: "A token with scope `read_repository` or `write_repository`
//! can access Git over HTTPS. Use the token as the password. You can set
//! the username to any string value. You should use `oauth2`"
//! (<https://docs.gitlab.com/api/oauth2/#access-git-over-https-with-access-token>).
//!
//! Not covered: pushing, the `refs/merge-requests/*` refs a real instance
//! also advertises, and Git LFS.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use axum::body::Bytes;
use axum::extract::State as Held;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use base64::Engine;

use super::auth::Ctx;
use super::http::{set, text};
use super::repo::Repo;
use super::state::{Role, State, Visibility};

const SCOPES: [&str; 3] = ["api", "read_repository", "write_repository"];

/// Which of the two requests this is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// `GET <project>.git/info/refs?service=git-upload-pack`.
    Advertise,
    /// `POST <project>.git/git-upload-pack`.
    UploadPack,
}

/// A plain-text refusal, as Git shows it after `remote:`.
fn refusal(status: u16, body: &str) -> Response {
    let mut response = text(status, "text/plain", body.as_bytes().to_vec());
    if status == 401 {
        set(&mut response, "www-authenticate", "Basic realm=\"GitLab\"");
    }
    response
}

/// The password of the request's HTTP Basic credentials, when they come
/// with a user name.
fn basic_password(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("authorization")?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (user, password) = decoded.split_once(':')?;
    (!user.trim().is_empty()).then(|| password.to_string())
}

/// The project's repository and default branch, if the caller may read its
/// code.
///
/// Not documented: the status and words of each refusal. They are what a
/// GitLab instance is seen to answer: 401 for missing or bad credentials,
/// 404 for a project the caller may not know of, 403 for one whose code the
/// caller may not read.
fn allowed(ctx: &Ctx, headers: &HeaderMap, full_path: &str) -> Result<(Repo, String), Response> {
    let denied = || {
        refusal(
            401,
            "HTTP Basic: Access denied. If a password was provided for Git authentication, the \
             password was incorrect or you're required to use a token instead of a password.\n",
        )
    };
    let mut state = ctx.lock();
    let now = ctx.clock.now();
    let user = match basic_password(headers) {
        Some(password) => {
            let token = state
                .tokens
                .iter_mut()
                .find(|token| token.secret == password)
                .filter(|token| !token.revoked && !token.expired(&ctx.clock))
                .filter(|token| {
                    token
                        .scopes
                        .iter()
                        .any(|held| SCOPES.contains(&held.as_str()))
                })
                .ok_or_else(denied)?;
            token.last_used_at = Some(now);
            let user = token.user_id;
            if state.user(user).is_none_or(|user| user.blocked) {
                return Err(refusal(403, "Your account has been blocked.\n"));
            }
            Some(user)
        }
        None => None,
    };
    let state: &State = &state;
    let project = state.find_project(full_path);
    let Some(project) = project.filter(|project| state.can_see(user, project)) else {
        // Without credentials Git is asked for some, whatever the path.
        return Err(match user {
            Some(_) => refusal(
                404,
                "The project you were looking for could not be found or you don't have \
                 permission to view it.\n",
            ),
            None => denied(),
        });
    };
    // A Guest reads code only in public and internal projects.
    if project.visibility == Visibility::Private
        && state.project_level(user, project) < Role::Reporter.level()
    {
        return Err(refusal(
            403,
            "You are not allowed to download code from this project.\n",
        ));
    }
    Ok((project.repo.clone(), project.default_branch.clone()))
}

/// A folder that is deleted when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes the repository as a bare Git repository: loose objects, packed
/// refs, and `HEAD` at the default branch.
fn write_bare(repo: &Repo, default_branch: &str, dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir.join("refs"))?;
    for object in repo.objects() {
        let folder = dir.join("objects").join(&object.id[..2]);
        let file = folder.join(&object.id[2..]);
        if file.exists() {
            continue;
        }
        std::fs::create_dir_all(&folder)?;
        let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        packed.write_all(format!("{} {}\0", object.kind, object.body.len()).as_bytes())?;
        packed.write_all(&object.body)?;
        std::fs::write(file, packed.finish()?)?;
    }
    let mut refs = String::new();
    for (kind, names) in [("heads", &repo.branches), ("tags", &repo.tags)] {
        for (name, sha) in names {
            refs.push_str(&format!("{sha} refs/{kind}/{name}\n"));
        }
    }
    std::fs::write(dir.join("packed-refs"), refs)?;
    std::fs::write(
        dir.join("HEAD"),
        format!("ref: refs/heads/{default_branch}\n"),
    )?;
    // GitLab serves any commit asked for by its SHA, which its own CI
    // relies on to fetch the commit of a pipeline.
    std::fs::write(
        dir.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = true\n\
         [uploadpack]\n\tallowAnySHA1InWant = true\n\tallowFilter = true\n",
    )
}

/// Runs `git upload-pack` on the repository with `input` and returns what
/// it wrote.
fn upload_pack(
    repo: &Repo,
    default_branch: &str,
    step: Step,
    protocol: Option<&str>,
    input: &[u8],
) -> std::io::Result<Vec<u8>> {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("gitlab-stand-in-{}", uuid::Uuid::new_v4())));
    write_bare(repo, default_branch, &scratch.0)?;
    let mut command = Command::new("git");
    command.args(["upload-pack", "--stateless-rpc"]);
    if step == Step::Advertise {
        command.arg("--advertise-refs");
    }
    command
        .arg(&scratch.0)
        // No setting of the developer's git reaches the stand-in.
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    match protocol {
        Some(protocol) => command.env("GIT_PROTOCOL", protocol),
        None => command.env_remove("GIT_PROTOCOL"),
    };
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().expect("the pipe to git");
    let input = input.to_vec();
    // Written from a thread of its own: git may answer before it has read
    // everything.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output()?;
    let _ = writer.join();
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "git upload-pack ended with {}",
            output.status
        )));
    }
    Ok(output.stdout)
}

/// Everything under the host that is neither the API nor OAuth: a project's
/// `.git` address, or nothing.
pub(crate) async fn serve(
    Held(ctx): Held<Ctx>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().trim_start_matches('/');
    let (full_path, step) = if let Some(project) = path.strip_suffix(".git/info/refs") {
        (project, Step::Advertise)
    } else if let Some(project) = path.strip_suffix(".git/git-upload-pack") {
        (project, Step::UploadPack)
    } else {
        return refusal(404, "Not Found\n");
    };
    let asked_right = match step {
        Step::Advertise => method == Method::GET && uri.query() == Some("service=git-upload-pack"),
        Step::UploadPack => method == Method::POST,
    };
    if !asked_right {
        // Pushing (`git-receive-pack`) and the old "dumb" protocol.
        return refusal(403, "The stand-in serves Git for reading only.\n");
    }
    let (repo, default_branch) = match allowed(&ctx, &headers, full_path) {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    // `version=2` and the like. Anything else never reaches git.
    let protocol = header("git-protocol")
        .filter(|value| {
            value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"=:".contains(&b))
        })
        .map(str::to_string);
    let mut input = body.to_vec();
    if header("content-encoding") == Some("gzip") {
        let mut plain = Vec::new();
        if flate2::read::GzDecoder::new(input.as_slice())
            .read_to_end(&mut plain)
            .is_err()
        {
            return refusal(400, "Bad request\n");
        }
        input = plain;
    }
    let is_v2 = protocol.as_deref().is_some_and(|p| p.contains("version=2"));
    let ran = tokio::task::spawn_blocking(move || {
        upload_pack(&repo, &default_branch, step, protocol.as_deref(), &input)
    })
    .await;
    let Ok(Ok(output)) = ran else {
        return refusal(500, "The stand-in could not run git upload-pack.\n");
    };
    let mut response = match step {
        Step::Advertise => {
            let mut answer = Vec::new();
            // Protocol version 2 starts with the capabilities at once.
            if !is_v2 {
                answer.extend_from_slice(b"001e# service=git-upload-pack\n0000");
            }
            answer.extend_from_slice(&output);
            text(200, "application/x-git-upload-pack-advertisement", answer)
        }
        Step::UploadPack => text(200, "application/x-git-upload-pack-result", output),
    };
    set(&mut response, "cache-control", "no-cache");
    response
}
