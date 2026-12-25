//! Runner-local dependency caches.
//!
//! Every build starts from a fresh clone, so the runner keeps the package
//! manager caches itself: one host directory per tool, handed to build steps
//! through the tool's own environment variable. The directories live outside
//! any build workspace and contain no symlinks, so VM isolation can share them
//! into a guest unchanged (see [`RunnerCaches::mounts`]).
//!
//! VM builds of a project share one set of directories that no other project
//! and no host build uses (see [`CacheScope`]).
//!
//! Lockfile hashes decide whether a build is a hit: a key that a previous
//! successful build recorded means the same dependency set is already on disk.
//! After each build the runner measures the caches and evicts the least
//! recently used entries until the total is under the cap.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const CACHE_DIR_ENV: &str = "OORE_RUNNER_CACHE_DIR";
pub(crate) const CACHE_MAX_GB_ENV: &str = "OORE_RUNNER_CACHE_MAX_GB";
/// Days a project's source clone is kept after its last build. With 0 the
/// runner keeps no source.
pub(crate) const SOURCE_CACHE_DAYS_ENV: &str = "OORE_RUNNER_SOURCE_CACHE_DAYS";
const DEFAULT_SOURCE_DAYS: u32 = 14;
const DEFAULT_MAX_BYTES: u64 = 50 * GIB;
const GIB: u64 = 1024 * 1024 * 1024;
const STATE_FILE: &str = "state.json";
/// Eviction stops below this share of the cap so the next build does not
/// immediately evict again.
const EVICTION_TARGET_PERCENT: u64 = 90;
const KEYS_PER_KIND: usize = 64;
const LOCKFILE_SCAN_DEPTH: usize = 5;
const LOCKFILE_SKIP_DIRS: [&str; 10] = [
    ".git",
    ".dart_tool",
    ".gradle",
    ".symlinks",
    "build",
    "DerivedData",
    "ephemeral",
    "node_modules",
    "Pods",
    ".fvm",
];

/// One host directory a build uses as a cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheMount {
    pub name: &'static str,
    /// The variable that points the tool at the directory. DerivedData and
    /// Android SDK packages have none; a VM copies those where the tool looks.
    pub env: Option<&'static str>,
    pub host_dir: PathBuf,
}

struct CacheDirSpec {
    name: &'static str,
    env: Option<&'static str>,
    /// Subtrees whose entries at the given depth are evicted as one unit; depth
    /// 0 is the subtree itself.
    /// Anything outside them is counted but never evicted.
    units: &'static [(&'static str, usize)],
    users: CacheUsers,
}

/// Which builds get a cache directory for their steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheUsers {
    AllBuilds,
    /// Host builds keep these where the tool itself does.
    VmBuilds,
    /// The runner keeps it to itself, so it is never shared into a VM.
    Runner,
}

/// Holds one folder per project whose builds run in a VM.
const VM_CACHES: &str = "vm";

/// The builds that share one set of cache directories. A guest can write
/// anything into its shares, so each project's VM builds have their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CacheScope {
    /// The project's folder name under [`VM_CACHES`]; `None` for host builds.
    vm_project: Option<String>,
}

impl CacheScope {
    /// Every host build on this runner.
    pub(crate) const HOST: Self = Self { vm_project: None };

    /// The VM builds of one project.
    pub(crate) fn vm(project_id: &str) -> Self {
        Self {
            vm_project: Some(hex::encode(&Sha256::digest(project_id.as_bytes())[..16])),
        }
    }

    /// The key of `name` in the runner's cache state.
    fn state_key(&self, name: &str) -> String {
        match &self.vm_project {
            Some(project) => format!("{VM_CACHES}/{project}/{name}"),
            None => name.to_string(),
        }
    }

    /// The caches that live in this scope.
    fn specs(&self) -> impl Iterator<Item = &'static CacheDirSpec> {
        let vm = self.vm_project.is_some();
        CACHE_DIRS.iter().filter(move |spec| match spec.users {
            CacheUsers::AllBuilds => true,
            CacheUsers::VmBuilds => vm,
            CacheUsers::Runner => !vm,
        })
    }
}

/// Holds one bare clone per project and repository (see
/// [`RunnerCaches::source_dir`]).
const SOURCE_CACHE: &str = "source";

const DERIVED_DATA: &str = "derived-data";

const CACHE_DIRS: [CacheDirSpec; 7] = [
    CacheDirSpec {
        name: "pub",
        env: Some("PUB_CACHE"),
        units: &[("hosted", 2), ("hosted-hashes", 2), ("git", 1)],
        users: CacheUsers::AllBuilds,
    },
    CacheDirSpec {
        name: "gradle",
        env: Some("GRADLE_USER_HOME"),
        units: &[
            ("caches", 1),
            ("wrapper/dists", 1),
            ("jdks", 1),
            ("daemon", 1),
            ("native", 1),
        ],
        users: CacheUsers::AllBuilds,
    },
    CacheDirSpec {
        name: "cocoapods",
        env: Some("CP_CACHE_DIR"),
        units: &[("Pods", 2)],
        users: CacheUsers::AllBuilds,
    },
    CacheDirSpec {
        name: "cocoapods-specs",
        env: Some("CP_HOME_DIR"),
        units: &[("repos", 1)],
        users: CacheUsers::AllBuilds,
    },
    CacheDirSpec {
        name: DERIVED_DATA,
        env: None,
        units: &[("", 0)],
        users: CacheUsers::VmBuilds,
    },
    // Android SDK packages VM builds installed; a host build installs into
    // the host's SDK, which persists on its own.
    CacheDirSpec {
        name: "android-sdk",
        env: None,
        units: &[
            ("platforms", 1),
            ("build-tools", 1),
            ("ndk", 1),
            ("cmake", 1),
        ],
        users: CacheUsers::VmBuilds,
    },
    CacheDirSpec {
        name: SOURCE_CACHE,
        env: None,
        units: &[(".", 1)],
        users: CacheUsers::Runner,
    },
];

/// The Gradle property that turns on its build cache.
const GRADLE_CACHING: &str = "org.gradle.caching";

/// The lockfiles that key each dependency cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockKind {
    Pub,
    Gradle,
    CocoaPods,
}

impl LockKind {
    const ALL: [LockKind; 3] = [LockKind::Pub, LockKind::Gradle, LockKind::CocoaPods];

    fn name(self) -> &'static str {
        match self {
            LockKind::Pub => "pub",
            LockKind::Gradle => "gradle",
            LockKind::CocoaPods => "cocoapods",
        }
    }

    fn lockfile_label(self) -> &'static str {
        match self {
            LockKind::Pub => "pubspec.lock",
            LockKind::Gradle => "Gradle wrapper",
            LockKind::CocoaPods => "Podfile.lock",
        }
    }

    fn matches(self, file_name: &str) -> bool {
        match self {
            LockKind::Pub => file_name == "pubspec.lock",
            LockKind::Gradle => matches!(
                file_name,
                "gradle-wrapper.properties"
                    | "libs.versions.toml"
                    | "settings.gradle"
                    | "settings.gradle.kts"
            ),
            LockKind::CocoaPods => file_name == "Podfile.lock",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CacheUsage {
    pub name: String,
    pub bytes: u64,
}

/// What the runner reports to the backend in `capabilities.caches`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CacheStats {
    pub total_bytes: u64,
    pub max_bytes: u64,
    pub measured_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purged_at: Option<i64>,
    #[serde(default)]
    pub evicted_bytes: u64,
    pub kinds: Vec<CacheUsage>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CacheState {
    #[serde(default)]
    keys: BTreeMap<String, BTreeMap<String, i64>>,
    #[serde(default)]
    purged_at: Option<i64>,
    #[serde(default)]
    stats: Option<CacheStats>,
}

/// The lockfile keys of one build, captured before its steps run.
#[derive(Debug, Default)]
pub(crate) struct CacheObservation {
    scope: CacheScope,
    keys: Vec<(LockKind, String)>,
    pub_packages: Vec<(String, String)>,
    /// Lines for the build log, one per cache.
    pub lines: Vec<String>,
    /// Whether the build should turn on Gradle's build cache.
    pub gradle_build_cache: bool,
    /// Whether the host's DerivedData has this project. Only logged for host
    /// builds: a VM build restores its own copy.
    pub derived_data_line: Option<String>,
}

pub(crate) struct RunnerCaches {
    root: PathBuf,
    max_bytes: u64,
    source_days: u32,
    /// Xcode's default DerivedData folder. Host builds leave DerivedData
    /// there; folders whose workspace is one of this runner's are ours.
    xcode_derived_data: Option<PathBuf>,
    /// The Gradle home builds used before the runner owned one. Its
    /// `gradle.properties` often carries proxy and JVM settings the host
    /// needs, so builds keep getting it.
    host_gradle_home: Option<PathBuf>,
    workspace_marker: String,
}

/// Where runner caches live by default: the user's cache folder, which is
/// `~/Library/Caches` on macOS and `$XDG_CACHE_HOME` or `~/.cache` elsewhere.
fn default_cache_parent(home: Option<&Path>) -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        return Some(home?.join("Library/Caches/build.oore/runner-caches"));
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".cache")))?;
    Some(base.join("oore/runner-caches"))
}

impl RunnerCaches {
    /// Resolves and creates the cache root for a runner.
    pub(crate) fn for_runner(runner_id: &str, workspace_prefix: &str) -> anyhow::Result<Self> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let root = match std::env::var_os(CACHE_DIR_ENV).filter(|value| !value.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => default_cache_parent(home.as_deref())
                .context("HOME is not set, so the runner cannot place its caches")?
                .join(runner_cache_id(runner_id)),
        };
        let max_bytes = std::env::var(CACHE_MAX_GB_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|gb| *gb > 0)
            .map_or(DEFAULT_MAX_BYTES, |gb| gb.saturating_mul(GIB));
        let xcode_derived_data = home
            .as_ref()
            .map(|home| home.join("Library/Developer/Xcode/DerivedData"));
        let mut caches = Self::new(root, max_bytes, xcode_derived_data, workspace_prefix)?;
        if let Some(days) = std::env::var(SOURCE_CACHE_DAYS_ENV)
            .ok()
            .and_then(|value| value.trim().parse().ok())
        {
            caches.source_days = days;
        }
        caches.host_gradle_home = std::env::var_os("GRADLE_USER_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(".gradle")));
        Ok(caches)
    }

    fn new(
        root: PathBuf,
        max_bytes: u64,
        xcode_derived_data: Option<PathBuf>,
        workspace_prefix: &str,
    ) -> anyhow::Result<Self> {
        create_private_dir_all(&root)?;
        let metadata = fs::symlink_metadata(&root)?;
        anyhow::ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "runner cache root {} is not a directory",
            root.display()
        );
        let caches = Self {
            root,
            max_bytes,
            source_days: DEFAULT_SOURCE_DAYS,
            xcode_derived_data,
            host_gradle_home: None,
            workspace_marker: format!("/{workspace_prefix}"),
        };
        caches.create_scope_dirs(&CacheScope::HOST)?;
        if let Err(error) = caches.move_shared_vm_caches() {
            eprintln!("Warning: could not move the VM caches of an older runner: {error}");
        }
        Ok(caches)
    }

    /// Runners up to 0.1.54-alpha.21 kept every project's VM DerivedData in one
    /// folder, by the same project names, and shared one set of Android SDK
    /// packages between all projects.
    fn move_shared_vm_caches(&self) -> std::io::Result<()> {
        let shared = self.root.join(DERIVED_DATA);
        if let Ok(projects) = fs::read_dir(&shared) {
            for project in projects.flatten() {
                let own = self.root.join(VM_CACHES).join(project.file_name());
                let target = own.join(DERIVED_DATA);
                if project.file_type()?.is_dir() && !target.exists() {
                    create_private_dir_all(&own)?;
                    fs::rename(project.path(), target)?;
                }
            }
        }
        remove_path(&shared)?;
        remove_path(&self.root.join("android-sdk"))
    }

    /// Where `scope` keeps its cache directories.
    fn scope_root(&self, scope: &CacheScope) -> PathBuf {
        match &scope.vm_project {
            Some(project) => self.root.join(VM_CACHES).join(project),
            None => self.root.clone(),
        }
    }

    fn create_scope_dirs(&self, scope: &CacheScope) -> std::io::Result<()> {
        let root = self.scope_root(scope);
        for spec in scope.specs() {
            create_private_dir_all(&root.join(spec.name))?;
        }
        Ok(())
    }

    /// The host scope and one scope for every project with VM caches.
    fn scopes(&self) -> Vec<CacheScope> {
        let mut scopes = vec![CacheScope::HOST];
        if let Ok(projects) = fs::read_dir(self.root.join(VM_CACHES)) {
            scopes.extend(projects.flatten().filter_map(|project| {
                project.file_type().ok()?.is_dir().then_some(CacheScope {
                    vm_project: Some(project.file_name().to_str()?.to_string()),
                })
            }));
        }
        scopes
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Every cache directory the build steps of `scope` use.
    pub(crate) fn mounts(&self, scope: &CacheScope) -> Vec<CacheMount> {
        let root = self.scope_root(scope);
        scope
            .specs()
            .filter(|spec| spec.users != CacheUsers::Runner)
            .map(|spec| CacheMount {
                name: spec.name,
                env: spec.env,
                host_dir: root.join(spec.name),
            })
            .collect()
    }

    /// The environment that points build steps at the host cache directories.
    pub(crate) fn step_env(&self) -> Vec<(String, String)> {
        self.mounts(&CacheScope::HOST)
            .into_iter()
            .filter_map(|mount| {
                mount.env.map(|env| {
                    (
                        env.to_string(),
                        mount.host_dir.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect()
    }

    /// Where the runner keeps its clone of `repo_url` for one project. Projects
    /// never share a clone, even of the same repository, so a build cannot see
    /// objects that only another project's credentials could fetch. `None` if
    /// the runner keeps no source.
    pub(crate) fn source_dir(&self, project_id: &str, repo_url: &str) -> Option<PathBuf> {
        if self.source_days == 0 {
            return None;
        }
        let digest = Sha256::digest(format!("{project_id}\0{repo_url}"));
        let dir = self
            .root
            .join(SOURCE_CACHE)
            .join(hex::encode(&digest[..16]));
        create_private_dir_all(&dir).ok()?;
        Some(dir)
    }

    /// Deletes the clones no build used for `source_days`. The runner is not
    /// told when a project is deleted, so this is what ends its source.
    fn remove_old_source(&self, now: i64) {
        let oldest = now - i64::from(self.source_days) * 24 * 60 * 60;
        let (_, clones) = measure_cache_dir(&self.root.join(SOURCE_CACHE), &[(".", 1)]);
        for clone in clones {
            if (self.source_days == 0 || clone.last_used < oldest)
                && let Err(error) = remove_path(&clone.path)
            {
                eprintln!(
                    "Warning: could not remove {}: {error}",
                    clone.path.display()
                );
            }
        }
    }

    /// The last measurement, so a restarted runner reports sizes at once.
    pub(crate) fn last_stats(&self) -> Option<CacheStats> {
        self.load_state().stats
    }

    pub(crate) fn purged_at(&self) -> Option<i64> {
        self.load_state().purged_at
    }

    /// Hashes the workspace lockfiles and describes each cache of `scope` as a
    /// hit or miss.
    pub(crate) fn observe(&self, scope: CacheScope, workspace: &Path) -> CacheObservation {
        let state = self.load_state();
        let lockfiles = find_lockfiles(workspace);
        let root = self.scope_root(&scope);
        let gradle = root.join("gradle");
        let mut observation = CacheObservation::default();
        let size = state.stats.as_ref().map_or_default(|stats| {
            format!(
                " ({} of {} used)",
                format_bytes(stats.total_bytes),
                format_bytes(self.max_bytes)
            )
        });
        observation
            .lines
            .push(format!("Dependency caches at {}{size}", root.display()));
        if let Err(error) = self.create_scope_dirs(&scope) {
            observation
                .lines
                .push(format!("  could not create the cache directories: {error}"));
        }
        if let Err(error) = self.remove_gradle_init_scripts(&gradle) {
            observation.lines.push(format!(
                "  gradle: could not remove init scripts of earlier builds: {error}"
            ));
        }
        match remove_damaged_gradle_outputs(&gradle) {
            Ok(true) => observation.lines.push(
                "  gradle: removed the compiled code of earlier builds, because a file of it was damaged"
                    .to_string(),
            ),
            Ok(false) => {}
            Err(error) => observation.lines.push(format!(
                "  gradle: could not remove damaged compiled code: {error}"
            )),
        }
        match self.sync_host_gradle_properties(&gradle) {
            Ok(Some(source)) => observation.lines.push(format!(
                "  gradle: using settings from {}",
                source.display()
            )),
            Ok(None) => {}
            Err(error) => observation.lines.push(format!(
                "  gradle: could not copy host gradle.properties: {error}"
            )),
        }

        for kind in LockKind::ALL {
            let files: Vec<&(String, PathBuf)> = lockfiles
                .iter()
                .filter(|(relative, _)| kind.matches(file_name_of(relative)))
                .collect();
            if files.is_empty() {
                observation.lines.push(format!(
                    "  {}: not used (no {})",
                    kind.name(),
                    kind.lockfile_label()
                ));
                continue;
            }
            let key = lockfile_key(&files);
            let hit = state
                .keys
                .get(&scope.state_key(kind.name()))
                .is_some_and(|keys| keys.contains_key(&key));
            let short = &key[..12];
            observation.lines.push(if hit {
                format!(
                    "  {}: hit ({} {short}), dependencies are already cached",
                    kind.name(),
                    kind.lockfile_label()
                )
            } else {
                format!(
                    "  {}: miss ({} {short}), dependencies will be downloaded and cached",
                    kind.name(),
                    kind.lockfile_label()
                )
            });
            if kind == LockKind::Pub {
                for (_, path) in &files {
                    if let Ok(raw) = fs::read_to_string(path) {
                        observation.pub_packages.extend(hosted_pub_packages(&raw));
                    }
                }
            }
            observation.keys.push((kind, key));
            if kind == LockKind::Gradle && !sets_gradle_caching(&gradle, &files) {
                observation.gradle_build_cache = true;
                observation.lines.push(format!(
                    "  gradle: reusing compiled code of earlier builds ({GRADLE_CACHING}=false in gradle.properties turns this off)"
                ));
            }
        }

        let derived_data_hit = self
            .owned_xcode_derived_data()
            .iter()
            .any(|(_, workspace_path)| workspace_path.starts_with(&*workspace.to_string_lossy()));
        if workspace.join("ios").is_dir() || workspace.join("macos").is_dir() {
            observation.derived_data_line = Some(format!(
                "  derived data: {}",
                if derived_data_hit {
                    "hit, Xcode reuses this project's DerivedData"
                } else {
                    "miss, Xcode starts a new DerivedData folder for this project"
                }
            ));
        }
        observation.scope = scope;
        observation
    }

    /// Removes the init scripts an earlier build left in the runner's Gradle
    /// home: Gradle runs them in every later build. The user's own Gradle home
    /// is never touched, even when the runner's one points at it.
    fn remove_gradle_init_scripts(&self, managed: &Path) -> std::io::Result<()> {
        if !fs::symlink_metadata(managed)?.is_dir() {
            return Ok(());
        }
        if let Some(host) = &self.host_gradle_home
            && fs::canonicalize(host)
                .is_ok_and(|host| fs::canonicalize(managed).map_or(true, |managed| managed == host))
        {
            return Ok(());
        }
        // `gradle.properties.tmp` is written below; a link there would send
        // the host's settings elsewhere.
        for name in [
            "init.d",
            "init.gradle",
            "init.gradle.kts",
            "gradle.properties.tmp",
        ] {
            remove_path(&managed.join(name))?;
        }
        Ok(())
    }

    /// Copies the host's `gradle.properties` into the runner's Gradle home so
    /// proxy (`systemProp.*`) and JVM settings still apply. A copy, not a
    /// symlink, so the directory stays self-contained for VM mounts.
    fn sync_host_gradle_properties(&self, managed: &Path) -> std::io::Result<Option<PathBuf>> {
        let target = managed.join("gradle.properties");
        let source = self
            .host_gradle_home
            .as_ref()
            .map(|home| home.join("gradle.properties"))
            .filter(|source| *source != target);
        let content = match source.as_deref().map(fs::read) {
            Some(Ok(content)) => content,
            Some(Err(error)) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {
                remove_path(&target)?;
                return Ok(None);
            }
        };
        if fs::read(&target).ok().as_deref() != Some(content.as_slice()) {
            let temporary = managed.join("gradle.properties.tmp");
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(&content)?;
            file.sync_all()?;
            fs::rename(&temporary, &target)?;
        }
        Ok(source)
    }

    /// Records a finished build. Keys are kept only for successful builds, so a
    /// hit always means a build with these lockfiles has completed before.
    pub(crate) fn record(&self, observation: &CacheObservation, succeeded: bool, now: i64) {
        if !succeeded {
            return;
        }
        let mut state = self.load_state();
        for (kind, key) in &observation.keys {
            let keys = state
                .keys
                .entry(observation.scope.state_key(kind.name()))
                .or_default();
            keys.insert(key.clone(), now);
            while keys.len() > KEYS_PER_KIND {
                let Some(oldest) = keys
                    .iter()
                    .min_by_key(|(_, used)| **used)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                keys.remove(&oldest);
            }
        }
        if let Err(error) = self.save_state(&state) {
            eprintln!("Warning: could not save runner cache state: {error:#}");
        }
        // Package directories are the eviction units of the pub cache; mark the
        // ones this build used so eviction sees them as recent.
        let pub_root = real_subdir(&self.scope_root(&observation.scope), "pub/hosted");
        if let Some(hosts) = pub_root.and_then(|root| fs::read_dir(root).ok()) {
            let used_now = fs::FileTimes::new().set_modified(std::time::SystemTime::now());
            for host in hosts.flatten() {
                for (name, version) in &observation.pub_packages {
                    if host.file_type().is_ok_and(|file_type| file_type.is_dir())
                        && let Some(dir) = real_subdir(&host.path(), &format!("{name}-{version}"))
                    {
                        let _ = fs::set_times(&dir, used_now);
                    }
                }
            }
        }
    }

    /// Removes old source, measures every cache, evicts least recently used
    /// entries above the cap, and stores the result.
    pub(crate) fn maintain(&self, now: i64) -> CacheStats {
        self.remove_old_source(now);
        let mut units = Vec::new();
        let mut kinds: Vec<CacheUsage> = CACHE_DIRS
            .iter()
            .map(|spec| CacheUsage {
                name: spec.name.to_string(),
                bytes: 0,
            })
            .collect();
        let mut total = 0u64;
        for scope in self.scopes() {
            let root = self.scope_root(&scope);
            for spec in scope.specs() {
                let (bytes, kind_units) = measure_cache_dir(&root.join(spec.name), spec.units);
                total += bytes;
                if let Some(kind) = kinds.iter_mut().find(|kind| kind.name == spec.name) {
                    kind.bytes += bytes;
                }
                units.extend(
                    kind_units
                        .into_iter()
                        .map(|unit| (spec.name, scope.clone(), unit)),
                );
            }
        }
        let mut xcode_bytes = 0;
        for (folder, _) in self.owned_xcode_derived_data() {
            let usage = measure(&folder);
            xcode_bytes += usage.bytes;
            units.push((
                DERIVED_DATA,
                CacheScope::HOST,
                Unit {
                    path: folder,
                    bytes: usage.bytes,
                    last_used: usage.newest,
                },
            ));
        }
        if let Some(derived) = kinds.iter_mut().find(|kind| kind.name == DERIVED_DATA) {
            derived.bytes += xcode_bytes;
        }
        total += xcode_bytes;

        let mut evicted = 0u64;
        let mut evicted_kinds = std::collections::HashSet::new();
        if total > self.max_bytes {
            let target = self.max_bytes / 100 * EVICTION_TARGET_PERCENT;
            units.sort_by_key(|(_, _, unit)| unit.last_used);
            let mut gradle_stopped = false;
            for (name, scope, unit) in units {
                if total <= target {
                    break;
                }
                // A VM's daemons end with the VM.
                if name == "gradle" && scope == CacheScope::HOST && !gradle_stopped {
                    stop_gradle_daemons(&self.root.join("gradle"));
                    gradle_stopped = true;
                }
                if remove_path(&unit.path).is_ok() {
                    total = total.saturating_sub(unit.bytes);
                    evicted += unit.bytes;
                    evicted_kinds.insert(scope.state_key(name));
                    if let Some(kind) = kinds.iter_mut().find(|kind| kind.name == name) {
                        kind.bytes = kind.bytes.saturating_sub(unit.bytes);
                    }
                }
            }
        }

        let mut state = self.load_state();
        let stats = CacheStats {
            total_bytes: total,
            max_bytes: self.max_bytes,
            measured_at: now,
            purged_at: state.purged_at,
            evicted_bytes: evicted,
            kinds,
        };
        state.stats = Some(stats.clone());
        // A trimmed cache no longer holds everything its lockfiles need.
        state
            .keys
            .retain(|kind, _| !evicted_kinds.contains(kind.as_str()));
        if let Err(error) = self.save_state(&state) {
            eprintln!("Warning: could not save runner cache state: {error:#}");
        }
        stats
    }

    /// Deletes every cached dependency and forgets every key.
    pub(crate) fn purge(&self, requested_at: i64, now: i64) -> anyhow::Result<CacheStats> {
        stop_gradle_daemons(&self.root.join("gradle"));
        for spec in &CACHE_DIRS {
            remove_path(&self.root.join(spec.name))?;
        }
        remove_path(&self.root.join(VM_CACHES))?;
        self.create_scope_dirs(&CacheScope::HOST)?;
        for (folder, _) in self.owned_xcode_derived_data() {
            remove_path(&folder)?;
        }
        let state = CacheState {
            purged_at: Some(requested_at),
            ..CacheState::default()
        };
        self.save_state(&state)?;
        Ok(self.maintain(now))
    }

    fn owned_xcode_derived_data(&self) -> Vec<(PathBuf, String)> {
        let Some(root) = self.xcode_derived_data.as_deref() else {
            return Vec::new();
        };
        let Ok(entries) = fs::read_dir(root) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !fs::symlink_metadata(&path).ok()?.is_dir() {
                    return None;
                }
                let workspace = derived_data_workspace_path(&path.join("info.plist"))?;
                workspace
                    .contains(&self.workspace_marker)
                    .then_some((path, workspace))
            })
            .collect()
    }

    fn load_state(&self) -> CacheState {
        fs::read(self.root.join(STATE_FILE))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    fn save_state(&self, state: &CacheState) -> anyhow::Result<()> {
        let path = self.root.join(STATE_FILE);
        let temporary = self.root.join(format!("{STATE_FILE}.tmp"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(state)?)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)?;
        Ok(())
    }
}

fn runner_cache_id(runner_id: &str) -> String {
    let digest = Sha256::digest(runner_id.as_bytes());
    hex::encode(&digest[..8])
}

fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

pub(crate) fn remove_path(path: &Path) -> std::io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn file_name_of(relative: &str) -> &str {
    relative.rsplit('/').next().unwrap_or(relative)
}

/// Lockfiles in the checkout, as (path relative to the workspace, full path).
fn find_lockfiles(workspace: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let mut pending = vec![(workspace.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if file_type.is_dir() {
                if depth < LOCKFILE_SCAN_DEPTH && !LOCKFILE_SKIP_DIRS.contains(&name.as_ref()) {
                    pending.push((path, depth + 1));
                }
            } else if file_type.is_file()
                && LockKind::ALL.iter().any(|kind| kind.matches(&name))
                && let Ok(relative) = path.strip_prefix(workspace)
            {
                found.push((relative.to_string_lossy().replace('\\', "/"), path));
            }
        }
    }
    found.sort();
    found
}

/// Empties Gradle's build cache when a build found a damaged entry in it.
/// Gradle fails such a build and renames the entry to `*.failed`. It meets only
/// one per build, so a disk that lost several would fail a build for each.
fn remove_damaged_gradle_outputs(gradle_home: &Path) -> std::io::Result<bool> {
    let Some(dir) = real_subdir(gradle_home, "caches/build-cache-1") else {
        return Ok(false);
    };
    let entries: Vec<PathBuf> = fs::read_dir(dir)?
        .flatten()
        .map(|entry| entry.path())
        .collect();
    let damaged = |path: &PathBuf| path.extension().is_some_and(|ending| ending == "failed");
    if !entries.iter().any(damaged) {
        return Ok(false);
    }
    // Entries have no ending. The lock and the cleanup dates stay.
    for path in entries
        .iter()
        .filter(|path| path.extension().is_none() || damaged(path))
    {
        remove_path(path)?;
    }
    Ok(true)
}

/// Whether the Gradle home or one of the project's builds has its own say on
/// Gradle's build cache.
fn sets_gradle_caching(gradle_home: &Path, files: &[&(String, PathBuf)]) -> bool {
    let builds = files.iter().filter_map(|(relative, path)| {
        // `gradle/wrapper/gradle-wrapper.properties` and
        // `gradle/libs.versions.toml` sit below the build's folder.
        let above = match file_name_of(relative) {
            "gradle-wrapper.properties" => 3,
            "libs.versions.toml" => 2,
            _ => 1,
        };
        path.ancestors().nth(above)
    });
    builds.chain([gradle_home]).any(|dir| {
        fs::read_to_string(dir.join("gradle.properties")).is_ok_and(|content| {
            content
                .lines()
                .any(|line| line.trim_start().starts_with(GRADLE_CACHING))
        })
    })
}

/// Turns on Gradle's build cache in a build's environment, unless `GRADLE_OPTS`
/// has its own say. Every build starts from a fresh checkout, so without it
/// Gradle compiles everything again. It is passed as a system property, which
/// reaches only this build and leaves its files alone.
pub(crate) fn add_gradle_build_cache(env: &mut Vec<(String, String)>, inherited: Option<String>) {
    let current = env
        .iter_mut()
        .rev()
        .find_map(|(key, value)| (key == "GRADLE_OPTS").then_some(value));
    let options = match &current {
        Some(value) => value.as_str(),
        None => inherited.as_deref().unwrap_or_default(),
    };
    if options.contains(GRADLE_CACHING) {
        return;
    }
    let options = format!("{options} -D{GRADLE_CACHING}=true")
        .trim_start()
        .to_string();
    match current {
        Some(value) => *value = options,
        None => env.push(("GRADLE_OPTS".to_string(), options)),
    }
}

fn lockfile_key(files: &[&(String, PathBuf)]) -> String {
    let mut hasher = Sha256::new();
    for (relative, path) in files {
        hasher.update(relative.as_bytes());
        hasher.update([0]);
        hasher.update(fs::read(path).unwrap_or_default());
        hasher.update([0]);
    }
    hex::encode(&hasher.finalize()[..16])
}

/// Hosted package names and versions from a `pubspec.lock`.
fn hosted_pub_packages(raw: &str) -> Vec<(String, String)> {
    let mut packages = Vec::new();
    let mut in_packages = false;
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut hosted = false;
    let mut flush = |name: &mut Option<String>, version: &mut Option<String>, hosted: &mut bool| {
        if let (Some(name), Some(version), true) = (name.take(), version.take(), *hosted) {
            packages.push((name, version));
        }
        *hosted = false;
    };
    for line in raw.lines() {
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if indent == 0 {
            flush(&mut name, &mut version, &mut hosted);
            in_packages = trimmed == "packages:";
            continue;
        }
        if !in_packages {
            continue;
        }
        if indent == 2 {
            flush(&mut name, &mut version, &mut hosted);
            name = trimmed
                .strip_suffix(':')
                .map(|value| value.trim_matches('"').to_string());
        } else if indent == 4 {
            if let Some(value) = trimmed.strip_prefix("version:") {
                version = Some(value.trim().trim_matches('"').to_string());
            } else if let Some(value) = trimmed.strip_prefix("source:") {
                hosted = value.trim() == "hosted";
            }
        }
    }
    flush(&mut name, &mut version, &mut hosted);
    packages
}

/// The `WorkspacePath` Xcode records in a DerivedData folder's `info.plist`.
fn derived_data_workspace_path(info_plist: &Path) -> Option<String> {
    let raw = fs::read_to_string(info_plist).ok()?;
    let after_key = raw.split("<key>WorkspacePath</key>").nth(1)?;
    let value = after_key
        .split("<string>")
        .nth(1)?
        .split("</string>")
        .next()?;
    Some(value.trim().to_string())
}

#[derive(Debug, Default, Clone, Copy)]
struct Usage {
    bytes: u64,
    newest: i64,
}

#[derive(Debug)]
struct Unit {
    path: PathBuf,
    bytes: u64,
    last_used: i64,
}

fn modified_unix(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs() as i64)
}

/// Bytes `path` takes on disk, counting everything under a directory.
pub(crate) fn allocated_size(path: &Path) -> u64 {
    measure(path).bytes
}

fn allocated_bytes(metadata: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        metadata.len()
    }
}

/// Disk usage and newest modification time of a path, without following symlinks.
fn measure(path: &Path) -> Usage {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Usage::default();
    };
    let mut usage = Usage {
        bytes: allocated_bytes(&metadata),
        newest: modified_unix(&metadata),
    };
    if metadata.is_dir()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.flatten() {
            let child = measure(&entry.path());
            usage.bytes += child.bytes;
            usage.newest = usage.newest.max(child.newest);
        }
    }
    usage
}

/// Total usage of one cache directory plus its evictable units.
fn measure_cache_dir(dir: &Path, unit_roots: &[(&str, usize)]) -> (u64, Vec<Unit>) {
    let mut units = Vec::new();
    for (relative, depth) in unit_roots {
        if let Some(root) = real_subdir(dir, relative) {
            collect_units(&root, *depth, &mut units);
        }
    }
    (measure(dir).bytes, units)
}

/// `relative` under `dir`, if every step down is a real directory. Builds write
/// these trees, and a link in one must not lead the runner out of it.
fn real_subdir(dir: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => path.push(name),
            _ => return None,
        }
        if !fs::symlink_metadata(&path).ok()?.is_dir() {
            return None;
        }
    }
    Some(path)
}

fn collect_units(dir: &Path, depth: usize, units: &mut Vec<Unit>) {
    if depth == 0 {
        let usage = measure(dir);
        units.push(Unit {
            path: dir.to_path_buf(),
            bytes: usage.bytes,
            last_used: usage.newest,
        });
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|file_type| file_type.is_dir());
        if depth > 1 && is_dir {
            collect_units(&path, depth - 1, units);
        } else {
            let usage = measure(&path);
            units.push(Unit {
                path,
                bytes: usage.bytes,
                last_used: usage.newest,
            });
        }
    }
}

/// Gradle daemons keep cache files open, so stop the ones started against this
/// cache before deleting from it. Their log names carry the process id.
fn stop_gradle_daemons(gradle_home: &Path) {
    let Ok(versions) = fs::read_dir(gradle_home.join("daemon")) else {
        return;
    };
    for version in versions.flatten() {
        let Ok(logs) = fs::read_dir(version.path()) else {
            continue;
        };
        for log in logs.flatten() {
            let name = log.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|name| name.strip_circumfix("daemon-", ".out.log"))
                .and_then(|pid| pid.parse::<i32>().ok())
                .filter(|pid| *pid > 1)
            else {
                continue;
            };
            let is_gradle_daemon = std::process::Command::new("/bin/ps")
                .args(["-p", &pid.to_string(), "-o", "command="])
                .output()
                .ok()
                .is_some_and(|output| {
                    String::from_utf8_lossy(&output.stdout).contains("GradleDaemon")
                });
            if is_gradle_daemon {
                // SAFETY: plain signal delivery to a process this user owns.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caches(dir: &Path, max_bytes: u64) -> RunnerCaches {
        RunnerCaches::new(
            dir.join("caches"),
            max_bytes,
            Some(dir.join("DerivedData")),
            "oore-build-0123456789abcdef-",
        )
        .unwrap()
    }

    fn write(path: &Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oore-cache-test-{name}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn step_env_points_each_tool_at_its_own_directory() {
        let dir = temp_dir("env");
        let caches = caches(&dir, GIB);
        let env: BTreeMap<_, _> = caches.step_env().into_iter().collect();
        let root = dir.join("caches");
        assert_eq!(env["PUB_CACHE"], root.join("pub").to_string_lossy());
        assert_eq!(
            env["GRADLE_USER_HOME"],
            root.join("gradle").to_string_lossy()
        );
        assert_eq!(
            env["CP_CACHE_DIR"],
            root.join("cocoapods").to_string_lossy()
        );
        assert_eq!(
            env["CP_HOME_DIR"],
            root.join("cocoapods-specs").to_string_lossy()
        );
        assert_eq!(env.len(), 4);
        assert!(
            caches
                .mounts(&CacheScope::HOST)
                .iter()
                .all(|mount| mount.host_dir.is_dir() && mount.host_dir.starts_with(&root))
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn second_build_with_the_same_lockfiles_is_a_hit() {
        let dir = temp_dir("hit");
        let caches = caches(&dir, GIB);
        let workspace = dir.join("workspace");
        write(&workspace.join("pubspec.lock"), b"packages:\n");
        write(
            &workspace.join("android/gradle/wrapper/gradle-wrapper.properties"),
            b"distributionUrl=gradle-8.10-all.zip\n",
        );

        let first = caches.observe(CacheScope::HOST, &workspace);
        assert!(
            first
                .lines
                .iter()
                .any(|line| line.starts_with("  pub: miss"))
        );
        assert!(
            first
                .lines
                .iter()
                .any(|line| line.starts_with("  gradle: miss"))
        );
        assert!(
            first
                .lines
                .iter()
                .any(|line| line == "  cocoapods: not used (no Podfile.lock)")
        );

        caches.record(&first, false, 10);
        let after_failure = caches.observe(CacheScope::HOST, &workspace);
        assert!(
            after_failure
                .lines
                .iter()
                .any(|line| line.starts_with("  pub: miss"))
        );

        caches.record(&after_failure, true, 20);
        let second = caches.observe(CacheScope::HOST, &workspace);
        assert!(
            second
                .lines
                .iter()
                .any(|line| line.starts_with("  pub: hit"))
        );
        assert!(
            second
                .lines
                .iter()
                .any(|line| line.starts_with("  gradle: hit"))
        );

        write(&workspace.join("pubspec.lock"), b"packages:\n  args:\n");
        let changed = caches.observe(CacheScope::HOST, &workspace);
        assert!(
            changed
                .lines
                .iter()
                .any(|line| line.starts_with("  pub: miss"))
        );
        assert!(
            changed
                .lines
                .iter()
                .any(|line| line.starts_with("  gradle: hit"))
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn gradle_reuses_outputs_unless_the_app_or_the_host_decides() {
        let dir = temp_dir("gradle-cache");
        let caches = caches(&dir, GIB);
        let workspace = dir.join("workspace");
        let turned_on = || {
            caches
                .observe(CacheScope::HOST, &workspace)
                .gradle_build_cache
        };
        write(&workspace.join("pubspec.lock"), b"packages:\n");
        assert!(!turned_on(), "no Gradle build");

        let wrapper = workspace.join("app/android/gradle/wrapper/gradle-wrapper.properties");
        write(&wrapper, b"distributionUrl=gradle-9.5.0-all.zip\n");
        let properties = workspace.join("app/android/gradle.properties");
        write(&properties, b"# org.gradle.caching=false\n");
        assert!(turned_on());
        for value in ["org.gradle.caching=false", "  org.gradle.caching = true"] {
            write(&properties, format!("a=b\n{value}\n").as_bytes());
            assert!(!turned_on(), "{value}");
        }

        // Also when only its settings file or its version catalog is found.
        fs::remove_file(&wrapper).unwrap();
        for file in ["settings.gradle.kts", "gradle/libs.versions.toml"] {
            let file = workspace.join("app/android").join(file);
            write(&file, b"");
            assert!(!turned_on(), "{}", file.display());
            fs::remove_file(&properties).unwrap();
            assert!(turned_on(), "{}", file.display());
            write(&properties, b"org.gradle.caching=false\n");
            fs::remove_file(&file).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_damaged_gradle_output_removes_them_all() {
        let dir = temp_dir("gradle-damaged");
        let caches = caches(&dir, GIB);
        let workspace = dir.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let outputs = caches
            .scope_root(&CacheScope::HOST)
            .join("gradle/caches/build-cache-1");
        for name in ["0a", "0b", "build-cache-1.lock", "gc.properties"] {
            write(&outputs.join(name), b"x");
        }
        let names = || {
            let mut names: Vec<_> = fs::read_dir(&outputs)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        caches.observe(CacheScope::HOST, &workspace);
        assert_eq!(names().len(), 4);

        fs::rename(outputs.join("0a"), outputs.join("0a.failed")).unwrap();
        let observation = caches.observe(CacheScope::HOST, &workspace);
        assert_eq!(names(), ["build-cache-1.lock", "gc.properties"]);
        assert!(
            observation
                .lines
                .iter()
                .any(|line| line.contains("damaged"))
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_gradle_build_cache_joins_the_options_a_build_already_has() {
        let env = |pairs: &[(&str, &str)], inherited: Option<&str>| {
            let mut env: Vec<_> = pairs
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect();
            add_gradle_build_cache(&mut env, inherited.map(String::from));
            env.into_iter()
                .collect::<BTreeMap<_, _>>()
                .remove("GRADLE_OPTS")
        };
        let on = "-Dorg.gradle.caching=true";
        assert_eq!(env(&[], None).as_deref(), Some(on));
        assert_eq!(
            env(&[], Some("-Xmx1g")).unwrap(),
            format!("-Xmx1g {on}"),
            "the runner's own"
        );
        assert_eq!(
            env(&[("GRADLE_OPTS", "-Xmx2g")], Some("-Xmx1g")).unwrap(),
            format!("-Xmx2g {on}")
        );
        let off = "-Dorg.gradle.caching=false";
        assert_eq!(env(&[("GRADLE_OPTS", off)], None).unwrap(), off);
        assert_eq!(env(&[], Some(off)), None, "still inherited");
    }

    #[test]
    fn lockfiles_in_build_outputs_are_ignored() {
        let dir = temp_dir("skip");
        write(&dir.join("app/pubspec.lock"), b"a");
        write(&dir.join("build/pubspec.lock"), b"b");
        write(&dir.join("ios/Pods/Podfile.lock"), b"c");
        write(&dir.join("ios/Podfile.lock"), b"d");
        let found: Vec<String> = find_lockfiles(&dir)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(found, ["app/pubspec.lock", "ios/Podfile.lock"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hosted_packages_are_read_from_pubspec_lock() {
        let lock = r#"# Generated by pub
packages:
  args:
    dependency: transitive
    description:
      name: args
      url: "https://pub.dev"
    source: hosted
    version: "2.5.0"
  flutter:
    dependency: "direct main"
    description: flutter
    source: sdk
    version: "0.0.0"
sdks:
  dart: ">=3.4.0 <4.0.0"
"#;
        assert_eq!(
            hosted_pub_packages(lock),
            [("args".to_string(), "2.5.0".to_string())]
        );
    }

    #[test]
    fn a_successful_build_marks_its_pub_packages_as_recently_used() {
        let dir = temp_dir("pub-used");
        let caches = caches(&dir, GIB);
        let hosted = dir.join("caches/pub/hosted/pub.dev");
        let used = hosted.join("args-2.5.0");
        let unused = hosted.join("path-1.9.0");
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        for package in [&used, &unused] {
            write(&package.join("lib.dart"), b"library;");
            fs::set_times(package, fs::FileTimes::new().set_modified(past)).unwrap();
        }
        let modified = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
        let observation = CacheObservation {
            pub_packages: vec![("args".to_string(), "2.5.0".to_string())],
            ..CacheObservation::default()
        };

        // A failed build marks nothing.
        caches.record(&observation, false, 1);
        assert_eq!(modified(&used), modified(&unused));

        caches.record(&observation, true, 1);
        assert!(modified(&used) > modified(&unused));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eviction_drops_least_recently_used_entries_first() {
        let dir = temp_dir("evict");
        let cap = 3 * 1024 * 1024 / 2;
        let caches = caches(&dir, cap);
        let hosted = dir.join("caches/pub/hosted/pub.dev");
        let old = hosted.join("old-1.0.0");
        let fresh = hosted.join("fresh-1.0.0");
        write(&old.join("lib.dart"), &vec![1u8; 1024 * 1024]);
        write(&fresh.join("lib.dart"), &vec![2u8; 1024 * 1024]);
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        for path in [old.join("lib.dart"), old.clone()] {
            fs::File::open(&path).unwrap().set_modified(past).unwrap();
        }

        let stats = caches.maintain(100);
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(stats.evicted_bytes > 0);
        assert!(stats.total_bytes <= cap);
        assert_eq!(caches.last_stats(), Some(stats));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_clones_are_private_to_a_project_and_to_the_runner() {
        let dir = temp_dir("source");
        let caches = caches(&dir, GIB);
        let url = "https://github.com/acme/app.git";
        let clone = caches.source_dir("p1", url).unwrap();
        assert_eq!(clone, caches.source_dir("p1", url).unwrap());
        assert_ne!(clone, caches.source_dir("p2", url).unwrap());
        assert_ne!(clone, caches.source_dir("p1", "https://x/y.git").unwrap());
        // Never shared into a VM, where every project's source would be readable.
        assert!(
            caches
                .mounts(&CacheScope::vm("p1"))
                .iter()
                .all(|mount| !clone.starts_with(&mount.host_dir))
        );

        write(&clone.join("repo.git/pack"), &vec![1u8; 1024 * 1024]);
        let stats = caches.maintain(1);
        let source = stats.kinds.iter().find(|kind| kind.name == "source");
        assert!(source.unwrap().bytes >= 1024 * 1024);
        caches.purge(2, 3).unwrap();
        assert!(!clone.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn vm_builds_share_caches_only_within_their_project() {
        let dir = temp_dir("vm-scope");
        let caches = caches(&dir, GIB);
        let workspace = dir.join("workspace");
        write(&workspace.join("pubspec.lock"), b"packages:\n");
        let [one, two] = ["p1", "p2"].map(CacheScope::vm);
        let host = caches.mounts(&CacheScope::HOST);
        let first = caches.mounts(&one);
        let second = caches.mounts(&two);
        assert_eq!(first, caches.mounts(&CacheScope::vm("p1")));
        assert_eq!(first.len(), 6);
        for mount in &first {
            assert!(
                host.iter()
                    .chain(&second)
                    .all(|other| !mount.host_dir.starts_with(&other.host_dir)
                        && !other.host_dir.starts_with(&mount.host_dir)),
                "{mount:?} is shared"
            );
        }

        let is_hit = |scope: &CacheScope| {
            caches
                .observe(scope.clone(), &workspace)
                .lines
                .iter()
                .any(|line| line.starts_with("  pub: hit"))
        };
        caches.record(&caches.observe(one.clone(), &workspace), true, 1);
        assert!(is_hit(&one));
        assert!(!is_hit(&two));
        assert!(!is_hit(&CacheScope::HOST));

        let gradle = |scope: &CacheScope| caches.scope_root(scope).join("gradle");
        write(&gradle(&one).join("init.d/a.gradle"), b"");
        write(&gradle(&one).join("caches/modules-2/a.jar"), &[1; 1 << 20]);
        caches.observe(one.clone(), &workspace);
        assert!(!gradle(&one).join("init.d").exists());
        let stats = caches.maintain(2);
        let usage = stats.kinds.iter().find(|kind| kind.name == "gradle");
        assert!(usage.unwrap().bytes >= 1 << 20);

        caches.purge(3, 4).unwrap();
        assert!(!gradle(&one).exists());
        assert!(!is_hit(&one));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eviction_counts_every_project_and_forgets_only_what_it_trimmed() {
        let dir = temp_dir("vm-evict");
        let caches = caches(&dir, 3 << 19);
        let workspace = dir.join("workspace");
        write(&workspace.join("pubspec.lock"), b"packages:\n");
        let [old, fresh] = ["old", "fresh"].map(CacheScope::vm);
        let package = |scope: &CacheScope| {
            caches
                .scope_root(scope)
                .join("pub/hosted/pub.dev/args-2.5.0")
        };
        for scope in [&old, &fresh] {
            caches.record(&caches.observe(scope.clone(), &workspace), true, 1);
            write(&package(scope).join("lib.dart"), &[1; 1 << 20]);
        }
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        for path in [package(&old).join("lib.dart"), package(&old)] {
            fs::File::open(&path).unwrap().set_modified(past).unwrap();
        }

        caches.maintain(2);
        assert!(!package(&old).exists());
        assert!(package(&fresh).exists());
        let keys = caches.load_state().keys;
        assert!(!keys.contains_key(&old.state_key("pub")));
        assert!(keys.contains_key(&fresh.state_key("pub")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn eviction_stays_inside_the_caches() {
        let dir = temp_dir("evict-link");
        let caches = caches(&dir, 1);
        let outside = dir.join("outside");
        write(&outside.join("dists/keep"), &[1; 4096]);
        let scope = CacheScope::vm("p1");
        caches.create_scope_dirs(&scope).unwrap();
        let gradle = caches.scope_root(&scope).join("gradle");
        std::os::unix::fs::symlink(&outside, gradle.join("wrapper")).unwrap();
        std::os::unix::fs::symlink(outside.join("dists"), gradle.join("caches")).unwrap();

        caches.maintain(1);
        assert!(outside.join("dists/keep").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn vm_caches_of_an_older_runner_move_to_their_project() {
        let dir = temp_dir("vm-move");
        let scope = CacheScope::vm("p1");
        let project = scope.vm_project.clone().unwrap();
        let root = dir.join("caches");
        write(&root.join("derived-data").join(project).join("a/x"), b"x");
        write(&root.join("android-sdk/ndk/28/clang"), b"x");
        write(&root.join("pub/hosted/pub.dev/args-2.5.0/lib.dart"), b"x");

        let caches = caches(&dir, GIB);
        let own = caches.scope_root(&scope);
        assert!(own.join("derived-data/a/x").exists());
        assert!(!root.join("derived-data").exists());
        assert!(!root.join("android-sdk").exists());
        assert!(!own.join("pub").exists());
        assert!(root.join("pub/hosted/pub.dev/args-2.5.0/lib.dart").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_goes_some_time_after_the_last_build_or_is_never_kept() {
        let dir = temp_dir("source-age");
        let mut caches = caches(&dir, GIB);
        let clone = caches.source_dir("p1", "https://x/y.git").unwrap();
        write(&clone.join("repo.git/pack"), b"source");
        write(&dir.join("caches/pub/hosted/pub.dev/a-1/a.dart"), b"a");
        let built = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let day = 24 * 60 * 60;
        caches.maintain(built + 13 * day);
        assert!(clone.exists());
        caches.maintain(built + 15 * day);
        assert!(!clone.exists());
        // Only source goes by age.
        assert!(dir.join("caches/pub/hosted/pub.dev/a-1").exists());

        let clone = caches.source_dir("p1", "https://x/y.git").unwrap();
        write(&clone.join("repo.git/pack"), b"source");
        caches.source_days = 0;
        assert_eq!(caches.source_dir("p1", "https://x/y.git"), None);
        caches.maintain(built);
        assert!(!clone.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eviction_drops_a_source_clone_as_a_whole() {
        let dir = temp_dir("source-evict");
        let caches = caches(&dir, 1024 * 1024);
        let clone = caches.source_dir("p1", "https://x/y.git").unwrap();
        write(&clone.join("repo.git/pack"), &vec![1u8; 2 * 1024 * 1024]);
        assert!(caches.maintain(1).evicted_bytes >= 2 * 1024 * 1024);
        assert!(!clone.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn purge_clears_caches_keys_and_owned_derived_data() {
        let dir = temp_dir("purge");
        let caches = caches(&dir, GIB);
        let workspace = dir.join("oore-build-0123456789abcdef-aaaa");
        write(&workspace.join("pubspec.lock"), b"packages:\n");
        let observation = caches.observe(CacheScope::HOST, &workspace);
        caches.record(&observation, true, 1);
        write(&dir.join("caches/gradle/caches/modules-2/a.jar"), b"jar");

        let ours = dir.join("DerivedData/Runner-abc");
        write(
            &ours.join("info.plist"),
            format!(
                "<dict><key>WorkspacePath</key><string>{}/ios/Runner.xcworkspace</string></dict>",
                workspace.display()
            )
            .as_bytes(),
        );
        let theirs = dir.join("DerivedData/Personal-def");
        write(
            &theirs.join("info.plist"),
            b"<dict><key>WorkspacePath</key><string>/Users/me/app/ios/Runner.xcworkspace</string></dict>",
        );

        let stats = caches.purge(42, 50).unwrap();
        assert_eq!(stats.purged_at, Some(42));
        assert_eq!(caches.purged_at(), Some(42));
        assert!(!dir.join("caches/gradle/caches").exists());
        assert!(dir.join("caches/gradle").is_dir());
        assert!(!ours.exists());
        assert!(theirs.exists());
        let after = caches.observe(CacheScope::HOST, &workspace);
        assert!(
            after
                .lines
                .iter()
                .any(|line| line.starts_with("  pub: miss"))
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_gradle_properties_follow_builds_into_the_runner_gradle_home() {
        let dir = temp_dir("gradle-props");
        let mut caches = caches(&dir, GIB);
        let host = dir.join("host-gradle");
        caches.host_gradle_home = Some(host.clone());
        let workspace = dir.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let mirrored = dir.join("caches/gradle/gradle.properties");

        let props = b"systemProp.https.proxyHost=proxy.office\nsystemProp.https.proxyPort=3128\n";
        write(&host.join("gradle.properties"), props);
        let observation = caches.observe(CacheScope::HOST, &workspace);
        assert_eq!(fs::read(&mirrored).unwrap(), props);
        assert!(
            observation
                .lines
                .iter()
                .any(|line| line.starts_with("  gradle: using settings from"))
        );
        assert!(
            !fs::symlink_metadata(&mirrored)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        fs::remove_file(host.join("gradle.properties")).unwrap();
        caches.observe(CacheScope::HOST, &workspace);
        assert!(!mirrored.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn gradle_init_scripts_do_not_carry_over_between_builds() {
        let dir = temp_dir("gradle-init");
        let mut caches = caches(&dir, GIB);
        let workspace = dir.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let managed = dir.join("caches/gradle");
        let plant = |home: &Path| {
            write(&home.join("init.d/evil.gradle"), b"x");
            write(&home.join("init.gradle"), b"x");
            write(&home.join("init.gradle.kts"), b"x");
            write(&home.join("caches/modules-2/a.jar"), b"jar");
        };

        let host = dir.join("host-gradle");
        caches.host_gradle_home = Some(host.clone());
        plant(&host);
        plant(&managed);
        caches.observe(CacheScope::HOST, &workspace);
        for name in ["init.d", "init.gradle", "init.gradle.kts"] {
            assert!(!managed.join(name).exists(), "{name} survived");
            assert!(host.join(name).exists(), "{name} removed from the host");
        }
        assert!(managed.join("caches/modules-2/a.jar").exists());

        // The user's own Gradle home is left alone, named directly or linked.
        caches.host_gradle_home = Some(managed.clone());
        plant(&managed);
        caches.observe(CacheScope::HOST, &workspace);
        assert!(managed.join("init.gradle").exists());
        #[cfg(unix)]
        {
            caches.host_gradle_home = None;
            fs::remove_dir_all(&managed).unwrap();
            std::os::unix::fs::symlink(&host, &managed).unwrap();
            caches.observe(CacheScope::HOST, &workspace);
            assert!(host.join("init.gradle").exists());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bytes_are_formatted_for_the_build_log() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(3 * GIB / 2), "1.5 GB");
    }
}
