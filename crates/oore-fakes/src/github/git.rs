//! The little of Git the stand-in needs: file trees, object names, the
//! difference between two trees, and the history between two commits.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};

pub(crate) const FILE_MODE: &str = "100644";
pub(crate) const SYMLINK_MODE: &str = "120000";
pub(crate) const TREE_MODE: &str = "040000";
pub(crate) const NO_COMMIT: &str = "0000000000000000000000000000000000000000";

/// One file of a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Blob {
    pub data: Arc<Vec<u8>>,
    pub mode: &'static str,
    /// Git's name for the content.
    pub sha: String,
}

/// Every file of a commit, by its path.
pub(crate) type Tree = BTreeMap<String, Blob>;

pub(crate) fn sha1_hex(bytes: &[u8]) -> String {
    hex::encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, bytes))
}

/// The name Git gives a file's content.
pub(crate) fn blob_sha(data: &[u8]) -> String {
    let mut object = format!("blob {}\0", data.len()).into_bytes();
    object.extend_from_slice(data);
    sha1_hex(&object)
}

pub(crate) fn blob(data: Vec<u8>, mode: &'static str) -> Blob {
    Blob {
        sha: blob_sha(&data),
        data: Arc::new(data),
        mode,
    }
}

/// What a directory holds directly.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub name: String,
    pub path: String,
    /// `None` for a directory.
    pub blob: Option<Blob>,
    pub sha: String,
}

impl Entry {
    pub fn mode(&self) -> &'static str {
        self.blob.as_ref().map_or(TREE_MODE, |blob| blob.mode)
    }
}

/// The entries of `directory` (`""` for the root), sorted by name. Empty when
/// there is no such directory.
pub(crate) fn entries(tree: &Tree, directory: &str) -> Vec<Entry> {
    let prefix = if directory.is_empty() {
        String::new()
    } else {
        format!("{directory}/")
    };
    let mut names = BTreeSet::new();
    let mut found = Vec::new();
    for (path, blob) in tree.range(prefix.clone()..) {
        let Some(rest) = path.strip_prefix(&prefix) else {
            break;
        };
        let (name, is_file) = match rest.split_once('/') {
            Some((name, _)) => (name, false),
            None => (rest, true),
        };
        if !names.insert(name.to_string()) {
            continue;
        }
        let path = format!("{prefix}{name}");
        found.push(if is_file {
            Entry {
                name: name.to_string(),
                sha: blob.sha.clone(),
                blob: Some(blob.clone()),
                path,
            }
        } else {
            Entry {
                name: name.to_string(),
                sha: tree_sha(tree, &path),
                blob: None,
                path,
            }
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// A name for the directory's content. It changes when anything below the
/// directory does, as Git's does, but it is not the name Git would give.
pub(crate) fn tree_sha(tree: &Tree, directory: &str) -> String {
    let mut listing = Vec::new();
    for entry in entries(tree, directory) {
        listing.extend_from_slice(
            format!("{} {}\0{}", entry.mode(), entry.name, entry.sha).as_bytes(),
        );
    }
    let mut object = format!("tree {}\0", listing.len()).into_bytes();
    object.extend_from_slice(&listing);
    sha1_hex(&object)
}

/// Every entry below `directory`, directories included, in path order.
pub(crate) fn entries_below(tree: &Tree, directory: &str) -> Vec<Entry> {
    let mut all = Vec::new();
    for entry in entries(tree, directory) {
        let below = entry
            .blob
            .is_none()
            .then(|| entries_below(tree, &entry.path));
        all.push(entry);
        all.extend(below.unwrap_or_default());
    }
    all
}

/// The directory (`""` for the root) whose [`tree_sha`] is `sha`.
pub(crate) fn directory_named(tree: &Tree, sha: &str) -> Option<String> {
    if tree_sha(tree, "") == sha {
        return Some(String::new());
    }
    entries_below(tree, "")
        .into_iter()
        .find(|entry| entry.blob.is_none() && entry.sha == sha)
        .map(|entry| entry.path)
}

/// How one file differs between two trees.
#[derive(Debug, Clone)]
pub(crate) struct Change {
    pub filename: String,
    /// `added`, `removed`, `modified` or `renamed`.
    pub status: &'static str,
    pub previous_filename: Option<String>,
    pub sha: String,
    pub additions: usize,
    pub deletions: usize,
}

fn lines(blob: &Blob) -> Vec<&[u8]> {
    blob.data.split_inclusive(|byte| *byte == b'\n').collect()
}

/// The files that differ, in path order. A file that moved without a change
/// is one `renamed` entry, as Git reports an exact rename.
pub(crate) fn changes(old: &Tree, new: &Tree) -> Vec<Change> {
    let mut removed: Vec<(&String, &Blob)> = old
        .iter()
        .filter(|(path, _)| !new.contains_key(*path))
        .collect();
    let mut found = Vec::new();
    for (path, blob) in new {
        match old.get(path) {
            Some(before) if before == blob => {}
            Some(before) => {
                // Lines of one side that the other lacks: enough for the
                // counts, though not the diff Git would make.
                let (was, is) = (lines(before), lines(blob));
                let was_set: HashSet<&[u8]> = was.iter().copied().collect();
                let is_set: HashSet<&[u8]> = is.iter().copied().collect();
                found.push(Change {
                    filename: path.clone(),
                    status: "modified",
                    previous_filename: None,
                    sha: blob.sha.clone(),
                    additions: is.iter().filter(|line| !was_set.contains(*line)).count(),
                    deletions: was.iter().filter(|line| !is_set.contains(*line)).count(),
                });
            }
            None => {
                let from = removed
                    .iter()
                    .position(|(_, before)| before.sha == blob.sha);
                match from {
                    Some(index) => {
                        let (previous, _) = removed.remove(index);
                        found.push(Change {
                            filename: path.clone(),
                            status: "renamed",
                            previous_filename: Some(previous.clone()),
                            sha: blob.sha.clone(),
                            additions: 0,
                            deletions: 0,
                        });
                    }
                    None => found.push(Change {
                        filename: path.clone(),
                        status: "added",
                        previous_filename: None,
                        sha: blob.sha.clone(),
                        additions: lines(blob).len(),
                        deletions: 0,
                    }),
                }
            }
        }
    }
    for (path, blob) in removed {
        found.push(Change {
            filename: path.clone(),
            status: "removed",
            previous_filename: None,
            sha: blob.sha.clone(),
            additions: 0,
            deletions: lines(blob).len(),
        });
    }
    found.sort_by(|a, b| a.filename.cmp(&b.filename));
    found
}

/// What history needs to know of a commit.
pub(crate) trait Parents {
    fn parents(&self, sha: &str) -> &[String];
}

impl Parents for HashMap<String, super::CommitRecord> {
    fn parents(&self, sha: &str) -> &[String] {
        self.get(sha)
            .map_or(&[], |commit| commit.parents.as_slice())
    }
}

/// `sha` and everything it descends from, nearest first.
pub(crate) fn ancestors(history: &impl Parents, sha: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut order = Vec::new();
    let mut queue = VecDeque::from([sha.to_string()]);
    while let Some(next) = queue.pop_front() {
        if !seen.insert(next.clone()) {
            continue;
        }
        queue.extend(history.parents(&next).iter().cloned());
        order.push(next);
    }
    order
}

/// The nearest commit that both descend from.
pub(crate) fn merge_base(history: &impl Parents, a: &str, b: &str) -> Option<String> {
    let of_a: HashSet<String> = ancestors(history, a).into_iter().collect();
    ancestors(history, b)
        .into_iter()
        .find(|sha| of_a.contains(sha))
}
