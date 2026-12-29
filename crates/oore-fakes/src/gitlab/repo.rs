//! A project's repository: commits, each with the files it holds, and the
//! branches and tags that point at them.
//!
//! This is not Git. It keeps just enough for the API to answer as a real
//! repository would: history, trees, file contents and comparisons. Its
//! commits do carry the IDs Git gives them, so that [`Repo::objects`] can
//! hand the same history to a real `git` (see `git_http`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use ring::digest;

pub(crate) const ZEROS: &str = "0000000000000000000000000000000000000000";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn sha1(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, bytes).as_ref())
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

/// A commit a test pushes.
///
/// ```ignore
/// Commit::new("Add the workflow").put(".oore/release.yaml", "name: release\n")
/// ```
#[derive(Clone, Debug, Default)]
pub struct Commit {
    pub message: String,
    /// The pushing user's name and email, unless set.
    pub author: Option<(String, String)>,
    changes: Vec<Change>,
}

#[derive(Clone, Debug)]
enum Change {
    Put(String, Vec<u8>),
    Remove(String),
    Rename(String, String),
}

impl Commit {
    pub fn new(message: &str) -> Self {
        Self {
            message: message.to_string(),
            ..Self::default()
        }
    }

    /// Adds the file, or replaces its content.
    pub fn put(mut self, path: &str, content: impl AsRef<[u8]>) -> Self {
        self.changes
            .push(Change::Put(path.to_string(), content.as_ref().to_vec()));
        self
    }

    pub fn remove(mut self, path: &str) -> Self {
        self.changes.push(Change::Remove(path.to_string()));
        self
    }

    pub fn rename(mut self, from: &str, to: &str) -> Self {
        self.changes
            .push(Change::Rename(from.to_string(), to.to_string()));
        self
    }

    pub fn author(mut self, name: &str, email: &str) -> Self {
        self.author = Some((name.to_string(), email.to_string()));
        self
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Blob {
    /// The SHA-1 Git gives this content.
    pub id: String,
    pub content: Arc<Vec<u8>>,
}

impl Blob {
    fn new(content: Vec<u8>) -> Self {
        Self {
            id: object_id("blob", &content),
            content: Arc::new(content),
        }
    }
}

/// The ID Git gives an object of this kind and content.
fn object_id(kind: &str, body: &[u8]) -> String {
    let mut object = format!("{kind} {}\0", body.len()).into_bytes();
    object.extend_from_slice(body);
    sha1(&object)
}

/// One Git object: a blob, a tree or a commit, as Git stores it before
/// compression.
pub(crate) struct Object {
    pub id: String,
    pub kind: &'static str,
    pub body: Vec<u8>,
}

impl Object {
    fn new(kind: &'static str, body: Vec<u8>) -> Self {
        Self {
            id: object_id(kind, &body),
            kind,
            body,
        }
    }
}

/// A folder while its tree object is built.
#[derive(Default)]
struct Folder<'a> {
    folders: BTreeMap<&'a str, Folder<'a>>,
    files: BTreeMap<&'a str, &'a Blob>,
}

impl Folder<'_> {
    /// Adds this folder's tree object, and those of the folders in it, to
    /// `out`. Returns its ID. Every file is a plain one (mode `100644`).
    fn write(&self, out: &mut Vec<Object>) -> String {
        // Git sorts a tree by name, a folder as if its name ended in `/`.
        let mut entries: Vec<(String, &str, &str, String)> = Vec::new();
        for (name, folder) in &self.folders {
            entries.push((format!("{name}/"), "40000", name, folder.write(out)));
        }
        for (name, blob) in &self.files {
            entries.push((name.to_string(), "100644", name, blob.id.clone()));
        }
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let mut body = Vec::new();
        for (_, mode, name, id) in entries {
            body.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            body.extend_from_slice(&hex::decode(id).unwrap_or_default());
        }
        let tree = Object::new("tree", body);
        let id = tree.id.clone();
        out.push(tree);
        id
    }
}

/// The tree objects of `files`, the root's last.
fn trees(files: &Files) -> Vec<Object> {
    let mut root = Folder::default();
    for (path, blob) in files {
        let mut folder = &mut root;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_some() {
                folder = folder.folders.entry(part).or_default();
            } else {
                folder.files.insert(part, blob);
            }
        }
    }
    let mut out = Vec::new();
    root.write(&mut out);
    out
}

/// A commit object. Author and committer are the same, in UTC.
fn commit_object(
    tree: &str,
    parents: &[String],
    message: &str,
    (name, email): (&str, &str),
    at: i64,
) -> Object {
    let mut body = format!("tree {tree}\n");
    for parent in parents {
        body.push_str(&format!("parent {parent}\n"));
    }
    body.push_str(&format!("author {name} <{email}> {at} +0000\n"));
    body.push_str(&format!("committer {name} <{email}> {at} +0000\n\n"));
    body.push_str(message);
    if !message.ends_with('\n') {
        body.push('\n');
    }
    Object::new("commit", body.into_bytes())
}

pub(crate) type Files = BTreeMap<String, Blob>;

#[derive(Clone, Debug)]
pub(crate) struct Stored {
    pub id: String,
    /// The order commits arrived in, to sort history made within one second.
    pub seq: u64,
    pub parents: Vec<String>,
    pub message: String,
    pub author_name: String,
    pub author_email: String,
    pub at: i64,
    /// Every file in the repository at this commit.
    pub files: Arc<Files>,
}

impl Stored {
    pub fn title(&self) -> &str {
        self.message.lines().next().unwrap_or_default()
    }
}

/// How one file differs between two commits.
#[derive(Clone, Debug)]
pub(crate) struct Diff {
    pub old_path: String,
    pub new_path: String,
    pub new_file: bool,
    pub deleted_file: bool,
    pub renamed_file: bool,
}

/// One line of `git ls-tree`.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub is_tree: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Repo {
    pub commits: HashMap<String, Stored>,
    pub branches: BTreeMap<String, String>,
    pub tags: BTreeMap<String, String>,
}

impl Repo {
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty()
    }

    pub fn get(&self, sha: &str) -> Option<&Stored> {
        self.commits.get(sha)
    }

    /// The commit a full or shortened SHA names.
    pub fn by_sha(&self, sha: &str) -> Option<&Stored> {
        let sha = sha.to_ascii_lowercase();
        if let Some(found) = self.commits.get(&sha) {
            return Some(found);
        }
        if sha.len() < 7 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let mut matching = self.commits.values().filter(|c| c.id.starts_with(&sha));
        let found = matching.next()?;
        matching.next().is_none().then_some(found)
    }

    /// The commit a branch, tag, `HEAD` or SHA names.
    pub fn resolve(&self, reference: &str, default_branch: &str) -> Option<&Stored> {
        let name = if reference == "HEAD" {
            default_branch
        } else {
            reference
        };
        let short = name
            .strip_prefix("refs/heads/")
            .or_else(|| name.strip_prefix("refs/tags/"))
            .unwrap_or(name);
        self.branches
            .get(short)
            .or_else(|| self.tags.get(short))
            .and_then(|sha| self.commits.get(sha))
            .or_else(|| self.by_sha(name))
    }

    /// Adds a commit on top of `parents` and returns it.
    pub fn commit(
        &mut self,
        parents: Vec<String>,
        commit: &Commit,
        pusher: (&str, &str),
        at: i64,
    ) -> Stored {
        let mut files: Files = parents
            .first()
            .and_then(|parent| self.commits.get(parent))
            .map(|parent| (*parent.files).clone())
            .unwrap_or_default();
        for change in &commit.changes {
            match change {
                Change::Put(path, content) => {
                    files.insert(path.clone(), Blob::new(content.clone()));
                }
                Change::Remove(path) => {
                    files.remove(path);
                }
                Change::Rename(from, to) => {
                    if let Some(blob) = files.remove(from) {
                        files.insert(to.clone(), blob);
                    }
                }
            }
        }
        let author = match &commit.author {
            Some((name, email)) => (name.as_str(), email.as_str()),
            None => pusher,
        };
        self.store(parents, files, &commit.message, author, at)
    }

    /// Adds the commit that merges `source` into `target`: the target's
    /// files with what the source changed since the two parted.
    pub fn merge(
        &mut self,
        target: &str,
        source: &str,
        message: &str,
        author: (&str, &str),
        at: i64,
    ) -> Stored {
        let empty = Files::new();
        let files_of = |sha: &str| self.commits.get(sha).map_or(&empty, |c| &*c.files);
        let base = self.merge_base(target, source).map(|base| base.id.clone());
        let base_files = base.as_deref().map_or(&empty, files_of);
        let source_files = files_of(source);
        let mut files = files_of(target).clone();
        for diff in Self::diff(base_files, source_files) {
            if diff.deleted_file || diff.renamed_file {
                files.remove(&diff.old_path);
            }
            if let Some(blob) = source_files.get(&diff.new_path) {
                files.insert(diff.new_path, blob.clone());
            }
        }
        self.store(
            vec![target.to_string(), source.to_string()],
            files,
            message,
            author,
            at,
        )
    }

    fn store(
        &mut self,
        parents: Vec<String>,
        files: Files,
        message: &str,
        (author_name, author_email): (&str, &str),
        at: i64,
    ) -> Stored {
        let tree = trees(&files).pop().map(|root| root.id).unwrap_or_default();
        let id = commit_object(&tree, &parents, message, (author_name, author_email), at).id;
        // As in Git, the same files, parents, message, author and second
        // give the same commit.
        if let Some(known) = self.commits.get(&id) {
            return known.clone();
        }
        let seq = self.commits.len() as u64 + 1;
        let stored = Stored {
            id: id.clone(),
            seq,
            parents,
            message: message.to_string(),
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            at,
            files: Arc::new(files),
        };
        self.commits.insert(id, stored.clone());
        stored
    }

    /// Every object of the repository, as Git would hold it: each commit
    /// with its trees and blobs. An object may come more than once.
    pub fn objects(&self) -> Vec<Object> {
        let mut out = Vec::new();
        for commit in self.commits.values() {
            for blob in commit.files.values() {
                out.push(Object::new("blob", (*blob.content).clone()));
            }
            let mut tree_objects = trees(&commit.files);
            let tree = tree_objects.last().map(|root| root.id.clone());
            out.append(&mut tree_objects);
            out.push(commit_object(
                &tree.unwrap_or_default(),
                &commit.parents,
                &commit.message,
                (&commit.author_name, &commit.author_email),
                commit.at,
            ));
        }
        out
    }

    /// Every commit reachable from `sha`, itself included.
    pub fn ancestors(&self, sha: &str) -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut todo = vec![sha.to_string()];
        while let Some(next) = todo.pop() {
            if let Some(commit) = self.commits.get(&next)
                && seen.insert(next)
            {
                todo.extend(commit.parents.iter().cloned());
            }
        }
        seen
    }

    /// The history of `sha`, newest first.
    pub fn log(&self, sha: &str) -> Vec<&Stored> {
        let mut commits: Vec<&Stored> = self
            .ancestors(sha)
            .iter()
            .filter_map(|id| self.commits.get(id))
            .collect();
        commits.sort_by_key(|commit| std::cmp::Reverse(commit.seq));
        commits
    }

    /// The newest commit both histories share.
    pub fn merge_base(&self, a: &str, b: &str) -> Option<&Stored> {
        let of_a = self.ancestors(a);
        self.log(b)
            .into_iter()
            .find(|commit| of_a.contains(&commit.id))
    }

    /// The commits `to` has and `from` lacks, oldest first.
    pub fn between(&self, from: &str, to: &str) -> Vec<&Stored> {
        let known = self.ancestors(from);
        let mut commits: Vec<&Stored> = self
            .log(to)
            .into_iter()
            .filter(|commit| !known.contains(&commit.id))
            .collect();
        commits.reverse();
        commits
    }

    /// Whether `sha` is in the history of the branch.
    pub fn branch_contains(&self, branch: &str, sha: &str) -> bool {
        self.branches
            .get(branch)
            .is_some_and(|head| self.ancestors(head).contains(sha))
    }

    /// The entries of the folder `path` (`""` for the root), folders first,
    /// or `None` when the commit has no such folder.
    pub fn tree(files: &Files, path: &str, recursive: bool) -> Option<Vec<Entry>> {
        let path = path.trim_matches('/');
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        let mut trees: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        let mut blobs = Vec::new();
        for (file, blob) in files.iter() {
            let Some(rest) = file.strip_prefix(&prefix) else {
                continue;
            };
            let parts: Vec<&str> = rest.split('/').collect();
            let folders = if recursive { parts.len() - 1 } else { 1 };
            for depth in 1..=folders.min(parts.len() - 1) {
                let folder = format!("{prefix}{}", parts[..depth].join("/"));
                trees.entry(folder).or_default().push(&blob.id);
            }
            if recursive || parts.len() == 1 {
                blobs.push(Entry {
                    id: blob.id.clone(),
                    name: parts[parts.len() - 1].to_string(),
                    path: file.clone(),
                    is_tree: false,
                });
            }
        }
        if trees.is_empty() && blobs.is_empty() && !path.is_empty() {
            return None;
        }
        let mut entries: Vec<Entry> = trees
            .into_iter()
            .map(|(folder, ids)| Entry {
                id: sha1(format!("tree {folder} {}", ids.join(" ")).as_bytes()),
                name: folder.rsplit('/').next().unwrap_or_default().to_string(),
                path: folder,
                is_tree: true,
            })
            .collect();
        entries.extend(blobs);
        Some(entries)
    }

    /// The files that differ from `old` to `new`. A file that left one path
    /// and came back unchanged at another is a rename, as Git reports it.
    pub fn diff(old: &Files, new: &Files) -> Vec<Diff> {
        let mut removed: Vec<(&String, &Blob)> = old
            .iter()
            .filter(|(path, _)| !new.contains_key(*path))
            .collect();
        let mut diffs = Vec::new();
        for (path, blob) in new {
            match old.get(path) {
                Some(before) if before.id == blob.id => {}
                Some(_) => diffs.push(Diff {
                    old_path: path.clone(),
                    new_path: path.clone(),
                    new_file: false,
                    deleted_file: false,
                    renamed_file: false,
                }),
                None => {
                    let from = removed.iter().position(|(_, gone)| gone.id == blob.id);
                    let renamed_from = from.map(|index| removed.remove(index).0.clone());
                    diffs.push(Diff {
                        old_path: renamed_from.clone().unwrap_or_else(|| path.clone()),
                        new_path: path.clone(),
                        new_file: renamed_from.is_none(),
                        deleted_file: false,
                        renamed_file: renamed_from.is_some(),
                    });
                }
            }
        }
        for (path, _) in removed {
            diffs.push(Diff {
                old_path: path.clone(),
                new_path: path.clone(),
                new_file: false,
                deleted_file: true,
                renamed_file: false,
            });
        }
        diffs.sort_by(|a, b| a.new_path.cmp(&b.new_path));
        diffs
    }

    /// The paths a commit added, modified and removed against its first
    /// parent, as a push event lists them.
    pub fn changed(&self, commit: &Stored) -> (Vec<String>, Vec<String>, Vec<String>) {
        let empty = Files::new();
        let before = commit
            .parents
            .first()
            .and_then(|parent| self.commits.get(parent))
            .map_or(&empty, |parent| &*parent.files);
        let (mut added, mut modified, mut removed) = (Vec::new(), Vec::new(), Vec::new());
        for diff in Self::diff(before, &commit.files) {
            if diff.renamed_file {
                removed.push(diff.old_path);
                added.push(diff.new_path);
            } else if diff.new_file {
                added.push(diff.new_path);
            } else if diff.deleted_file {
                removed.push(diff.old_path);
            } else {
                modified.push(diff.new_path);
            }
        }
        (added, modified, removed)
    }
}
