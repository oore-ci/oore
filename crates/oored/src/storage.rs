use std::collections::{BTreeMap, HashMap};
use std::io::SeekFrom;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Context;
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::presigning::PresigningConfig;
use axum::body::{Body, Bytes};
use oore_contract::{ArtifactStorageProvider, ArtifactStorageSettings, ArtifactStorageSource};
use sha2::{Digest, Sha256};
use sqlx::Row;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::crypto;
use crate::token::{generate_token, hash_token};
use crate::util::{now_unix, resolve_oored_data_dir};

#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub provider: ArtifactStorageProvider,
    pub endpoint: Option<String>,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

/// How long a runner that ended its upload waits for storage to say what it
/// has, and again to delete it. A proxy may cut a request that is silent for
/// ten seconds, so both have to fit.
pub(crate) const UPLOAD_END_LIMIT: Duration = Duration::from_secs(4);

/// What storage says about a file. A part it cannot tell is `None`.
#[derive(Debug, Default)]
pub struct StoredFile {
    pub size: Option<i64>,
    /// In lower-case hex.
    pub sha256: Option<String>,
}

#[derive(Clone)]
pub struct StorageClient {
    client: aws_sdk_s3::Client,
    bucket: String,
}

impl StorageClient {
    pub fn new(config: StorageConfig) -> anyhow::Result<Self> {
        if let Some(endpoint) = config.endpoint.as_deref() {
            validate_s3_transport_url(endpoint)?;
        }

        let credentials = Credentials::new(
            &config.access_key_id,
            &config.secret_access_key,
            None,
            None,
            "oore",
        );

        let mut s3_config_builder = aws_sdk_s3::config::Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(config.region))
            .credentials_provider(credentials)
            .force_path_style(true);

        if let Some(ref endpoint) = config.endpoint {
            s3_config_builder = s3_config_builder.endpoint_url(endpoint);
        }

        let s3_config = s3_config_builder.build();
        let client = aws_sdk_s3::Client::from_conf(s3_config);

        info!(bucket = %config.bucket, endpoint = ?config.endpoint, provider = %config.provider, "S3-compatible storage client initialized");

        Ok(Self {
            client,
            bucket: config.bucket,
        })
    }

    pub async fn generate_upload_url(
        &self,
        key: &str,
        ttl_secs: u64,
    ) -> Result<String, anyhow::Error> {
        let presigning_config = PresigningConfig::builder()
            .expires_in(Duration::from_secs(ttl_secs))
            .build()?;

        let presigned = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .presigned(presigning_config)
            .await?;

        let url = presigned.uri().to_string();
        validate_s3_transport_url(&url)?;
        Ok(url)
    }

    pub async fn generate_download_url(
        &self,
        key: &str,
        ttl_secs: u64,
    ) -> Result<String, anyhow::Error> {
        let presigning_config = PresigningConfig::builder()
            .expires_in(Duration::from_secs(ttl_secs))
            .build()?;

        let presigned = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .presigned(presigning_config)
            .await?;

        let url = presigned.uri().to_string();
        validate_s3_transport_url(&url)?;
        Ok(url)
    }

    /// Store a small object the daemon holds in memory.
    pub async fn put_object(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<(), anyhow::Error> {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .body(aws_sdk_s3::primitives::ByteStream::from(bytes))
            .send()
            .await
            .with_context(|| format!("failed to store S3 object: {key}"))?;
        Ok(())
    }

    /// Read a small object into memory. `None` when it is missing or larger
    /// than `max_bytes`.
    pub async fn get_object(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, anyhow::Error> {
        let output = match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(output) => output,
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|service| service.is_no_such_key()) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read S3 object: {key}"));
            }
        };
        if output
            .content_length()
            .is_some_and(|length| length < 0 || length as u64 > max_bytes as u64)
        {
            return Ok(None);
        }
        let bytes = output
            .body
            .collect()
            .await
            .with_context(|| format!("failed to read S3 object body: {key}"))?
            .into_bytes();
        if bytes.len() > max_bytes {
            return Ok(None);
        }
        Ok(Some(bytes.to_vec()))
    }

    /// Copies an object to a file without a name, for reading it in pieces.
    /// `None` when it is missing.
    pub async fn open_object(&self, key: &str) -> anyhow::Result<Option<std::fs::File>> {
        let output = match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(output) => output,
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|service| service.is_no_such_key()) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read S3 object: {key}"));
            }
        };
        let mut file = tokio::fs::File::from_std(tempfile::tempfile()?);
        tokio::io::copy(&mut output.body.into_async_read(), &mut file)
            .await
            .with_context(|| format!("failed to read S3 object body: {key}"))?;
        file.flush().await?;
        let mut file = file.into_std().await;
        std::io::Seek::rewind(&mut file)?;
        Ok(Some(file))
    }

    /// Asks for an object's size. S3 does not know the SHA-256 of what was sent
    /// to a signed address, so the checksum stays unread. Only a clear "not
    /// there" counts as missing: a runner can reach a store that this machine
    /// cannot, or that does not let it look.
    pub async fn stored_file(&self, key: &str) -> Option<StoredFile> {
        let answer = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send();
        match tokio::time::timeout(
            if cfg!(test) {
                Duration::from_secs(1)
            } else {
                UPLOAD_END_LIMIT
            },
            answer,
        )
        .await
        {
            Ok(Ok(object)) => Some(StoredFile {
                size: object.content_length(),
                sha256: None,
            }),
            Ok(Err(error))
                if error
                    .raw_response()
                    .is_some_and(|answer| answer.status().as_u16() == 404) =>
            {
                None
            }
            Ok(Err(error)) => {
                warn!(%key, ?error, "could not check an upload in S3; taking the runner's word");
                Some(StoredFile::default())
            }
            Err(_) => {
                warn!(%key, "S3 did not answer in time; taking the runner's word for an upload");
                Some(StoredFile::default())
            }
        }
    }

    pub async fn delete_object(&self, key: &str) -> Result<(), anyhow::Error> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .with_context(|| format!("failed to delete S3 object: {key}"))?;
        Ok(())
    }
}

fn validate_s3_transport_url(value: &str) -> anyhow::Result<()> {
    let parsed = url::Url::parse(value).context("invalid S3 endpoint URL")?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("S3 endpoint URL must not include credentials");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("S3 endpoint URL must include a host"))?;
    let loopback_host = host.strip_circumfix('[', ']').unwrap_or(host);

    match parsed.scheme() {
        "https" => Ok(()),
        "http" if crate::is_loopback_host(loopback_host) => Ok(()),
        "http" => anyhow::bail!("non-loopback S3 endpoints must use HTTPS"),
        _ => anyhow::bail!("S3 endpoint URL must use HTTP or HTTPS"),
    }
}

#[derive(Debug, Clone)]
struct LocalTokenEntry {
    key: String,
    expires_at: i64,
    sequence: u64,
}

const MAX_LOCAL_TOKENS: usize = 4096;
const MIN_CONCURRENT_LOCAL_DOWNLOADS: u64 = 16;
/// Below the 256 requests that oore-web passes on at once, so that pages still
/// load through it while every slot is taken.
const MAX_CONCURRENT_LOCAL_DOWNLOADS: u64 = 192;
/// A download that took nothing for this long gives its slot to a waiting one.
const LOCAL_DOWNLOAD_STALL: Duration = Duration::from_secs(120);
const LOCAL_DOWNLOAD_STALL_RECHECK: Duration = Duration::from_secs(5);
const LOCAL_DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;

struct LocalTokenStore {
    entries: HashMap<String, LocalTokenEntry>,
    expiry_order: BTreeMap<(i64, u64), String>,
    capacity: usize,
    next_sequence: u64,
}

impl LocalTokenStore {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity),
            expiry_order: BTreeMap::new(),
            capacity,
            next_sequence: 0,
        }
    }

    fn purge_expired(&mut self, now: i64) {
        while let Some((expires_at, token_hash)) = self
            .expiry_order
            .first_key_value()
            .map(|((expires_at, _), token_hash)| (*expires_at, token_hash.clone()))
        {
            if expires_at > now {
                break;
            }
            self.expiry_order.pop_first();
            self.entries.remove(&token_hash);
        }
    }

    fn insert(&mut self, token_hash: String, mut entry: LocalTokenEntry, now: i64) {
        self.purge_expired(now);
        while self.entries.len() >= self.capacity {
            let Some(((expires_at, _), oldest_hash)) = self.expiry_order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest_hash);
            debug_assert!(expires_at > now);
        }
        entry.sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.expiry_order
            .insert((entry.expires_at, entry.sequence), token_hash.clone());
        self.entries.insert(token_hash, entry);
    }

    fn get(&mut self, token_hash: &str, now: i64) -> Option<LocalTokenEntry> {
        self.purge_expired(now);
        self.entries.get(token_hash).cloned()
    }

    fn remove(&mut self, token_hash: &str, now: i64) -> Option<LocalTokenEntry> {
        self.purge_expired(now);
        let entry = self.entries.remove(token_hash)?;
        self.expiry_order
            .remove(&(entry.expires_at, entry.sequence));
        Some(entry)
    }
}

/// Allow enough open files for the downloads below and return the limit.
/// launchd starts a service with only 256.
fn raise_open_file_limit() -> u64 {
    const WANTED: libc::rlim_t = 4096;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit for the call to fill in.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return 0;
    }
    if limit.rlim_cur < WANTED.min(limit.rlim_max) {
        let raised = libc::rlimit {
            rlim_cur: WANTED.min(limit.rlim_max),
            ..limit
        };
        // SAFETY: `raised` is a valid rlimit, and the call only reads it.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const raised) } == 0 {
            limit = raised;
        }
    }
    limit.rlim_cur
}

/// A download holds a file and a connection. Keep the rest for everything else.
fn download_slots_for(open_files: u64) -> usize {
    (open_files.saturating_sub(128) / 2).clamp(
        MIN_CONCURRENT_LOCAL_DOWNLOADS,
        MAX_CONCURRENT_LOCAL_DOWNLOADS,
    ) as usize
}

/// Limits how many downloads run at once.
struct DownloadSlots {
    free: Arc<Semaphore>,
    waiting: AtomicUsize,
}

impl DownloadSlots {
    fn new(count: usize) -> Self {
        Self {
            free: Arc::new(Semaphore::new(count)),
            waiting: AtomicUsize::new(0),
        }
    }

    async fn acquire(&self) -> anyhow::Result<OwnedSemaphorePermit> {
        if let Ok(slot) = self.free.clone().try_acquire_owned() {
            return Ok(slot);
        }
        // Also counts down when the client leaves and this future is dropped.
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let _waiting = Waiting(&self.waiting);
        self.free
            .clone()
            .acquire_owned()
            .await
            .context("local artifact download limiter closed")
    }

    /// Wait until the client took the previous chunk. `None` when it left, or
    /// when it stalled and another download needs the slot. A paused download
    /// is left alone as long as there are slots.
    async fn room<'a, T>(&self, sender: &'a mpsc::Sender<T>) -> Option<mpsc::Permit<'a, T>> {
        let mut patience = LOCAL_DOWNLOAD_STALL;
        loop {
            match tokio::time::timeout(patience, sender.reserve()).await {
                Ok(room) => return room.ok(),
                Err(_) if self.waiting.load(Ordering::Relaxed) > 0 => return None,
                Err(_) => patience = LOCAL_DOWNLOAD_STALL_RECHECK,
            }
        }
    }
}

pub struct LocalStorageClient {
    base_dir: PathBuf,
    public_base_url: String,
    upload_tokens: Mutex<LocalTokenStore>,
    download_tokens: Mutex<LocalTokenStore>,
    download_slots: Arc<DownloadSlots>,
}

#[derive(Debug)]
pub enum LocalUploadOutcome {
    /// Holds the key the file is stored under.
    Stored(String),
    InvalidToken,
    TooLarge,
}

impl LocalStorageClient {
    pub fn new(base_dir: PathBuf, public_base_url: Option<String>) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&base_dir).with_context(|| {
            format!(
                "failed to create local artifacts directory: {}",
                base_dir.display()
            )
        })?;

        let public_base_url = public_base_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("http://127.0.0.1:8787")
            .trim_end_matches('/')
            .to_string();

        info!(base_dir = %base_dir.display(), public_base_url = %public_base_url, "local artifact storage initialized");

        Ok(Self {
            base_dir,
            public_base_url,
            upload_tokens: Mutex::new(LocalTokenStore::new(MAX_LOCAL_TOKENS)),
            download_tokens: Mutex::new(LocalTokenStore::new(MAX_LOCAL_TOKENS)),
            download_slots: Arc::new(DownloadSlots::new(download_slots_for(
                raise_open_file_limit(),
            ))),
        })
    }

    fn sanitize_rel_path(key: &str) -> anyhow::Result<PathBuf> {
        let mut rel = PathBuf::new();
        for component in Path::new(key).components() {
            match component {
                Component::Normal(part) => rel.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(anyhow::anyhow!("invalid artifact key path"));
                }
            }
        }

        if rel.is_empty() {
            return Err(anyhow::anyhow!("invalid artifact key path"));
        }

        Ok(rel)
    }

    fn full_path_for_key(&self, key: &str) -> anyhow::Result<PathBuf> {
        let rel = Self::sanitize_rel_path(key)?;
        Ok(self.base_dir.join(rel))
    }

    async fn issue_token(map: &Mutex<LocalTokenStore>, key: &str, ttl_secs: u64) -> String {
        let token = generate_token();
        let token_hash = hash_token(&token);
        let now = now_unix();
        let mut guard = map.lock().await;
        guard.insert(
            token_hash,
            LocalTokenEntry {
                key: key.to_string(),
                expires_at: now + ttl_secs as i64,
                sequence: 0,
            },
            now,
        );
        token
    }

    pub async fn generate_upload_url(&self, key: &str, ttl_secs: u64) -> String {
        let token = Self::issue_token(&self.upload_tokens, key, ttl_secs).await;
        format!(
            "{}/v1/artifacts/local-upload/{}",
            self.public_base_url, token
        )
    }

    pub async fn generate_download_url(&self, key: &str, ttl_secs: u64) -> String {
        let token = Self::issue_token(&self.download_tokens, key, ttl_secs).await;
        // Resolve browser downloads against the requesting instance, including custom ports.
        format!("/v1/artifacts/download/{token}")
    }

    pub async fn generate_download_url_with_base(
        &self,
        key: &str,
        ttl_secs: u64,
        public_base_url: Option<&str>,
        query_pair: Option<(&str, &str)>,
    ) -> String {
        let token = Self::issue_token(&self.download_tokens, key, ttl_secs).await;
        let base = public_base_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("")
            .trim_end_matches('/');
        let mut url = format!("{base}/install/download/{token}");
        if let Some((key, value)) = query_pair {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair(key, value)
                .finish();
            url.push('?');
            url.push_str(&query);
        }
        url
    }

    pub async fn handle_upload(
        &self,
        token: &str,
        body: Body,
        max_bytes: usize,
    ) -> anyhow::Result<LocalUploadOutcome> {
        let token_hash = hash_token(token);
        let now = now_unix();
        let entry = {
            let mut guard = self.upload_tokens.lock().await;
            guard.remove(&token_hash, now)
        };

        let Some(entry) = entry else {
            return Ok(LocalUploadOutcome::InvalidToken);
        };

        let path = self.full_path_for_key(&entry.key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| {
                format!("failed to create parent directory: {}", parent.display())
            })?;
        }

        let temp_path = path.with_file_name(format!("oore-upload-{}.tmp", Uuid::new_v4()));
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)
            .await
            .with_context(|| format!("failed to create upload file: {}", temp_path.display()))?;
        let result = Self::write_upload(file, &temp_path, &path, entry.key, body, max_bytes).await;
        if !matches!(result, Ok(LocalUploadOutcome::Stored(_))) {
            match tokio::fs::remove_file(&temp_path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(cleanup_error) => {
                    return match result {
                        Err(error) => Err(error.context(format!(
                            "failed to remove partial upload {}: {cleanup_error}",
                            temp_path.display()
                        ))),
                        Ok(_) => Err(cleanup_error).with_context(|| {
                            format!("failed to remove partial upload: {}", temp_path.display())
                        }),
                    };
                }
            }
        }

        result
    }

    async fn write_upload(
        mut file: tokio::fs::File,
        temp_path: &Path,
        path: &Path,
        key: String,
        body: Body,
        max_bytes: usize,
    ) -> anyhow::Result<LocalUploadOutcome> {
        let mut bytes_read = 0usize;
        let mut stream = body.into_data_stream();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("failed to read artifact upload body")?;
            bytes_read = match bytes_read.checked_add(chunk.len()) {
                Some(total) if total <= max_bytes => total,
                _ => return Ok(LocalUploadOutcome::TooLarge),
            };
            file.write_all(&chunk)
                .await
                .with_context(|| format!("failed to write upload file: {}", temp_path.display()))?;
        }

        file.flush()
            .await
            .with_context(|| format!("failed to flush upload file: {}", temp_path.display()))?;
        drop(file);
        tokio::fs::rename(temp_path, path).await.with_context(|| {
            format!(
                "failed to publish artifact {} from {}",
                path.display(),
                temp_path.display()
            )
        })?;

        Ok(LocalUploadOutcome::Stored(key))
    }

    pub async fn handle_download(
        &self,
        token: &str,
    ) -> anyhow::Result<Option<LocalDownloadPayload>> {
        let token_hash = hash_token(token);
        let now = now_unix();

        let entry = {
            let mut guard = self.download_tokens.lock().await;
            guard.get(&token_hash, now)
        };

        let Some(entry) = entry else {
            return Ok(None);
        };

        let path = self.full_path_for_key(&entry.key)?;
        let slot = self.download_slots.acquire().await?;
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to open {}", path.display()));
            }
        };

        let metadata = file
            .metadata()
            .await
            .with_context(|| format!("failed to stat {}", path.display()))?;
        let modified = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let size = metadata.len();

        let file_name = Path::new(&entry.key)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact.bin")
            .to_string();

        Ok(Some(LocalDownloadPayload {
            etag: format!(
                "\"{}\"",
                hash_token(&format!("{}\n{size}\n{modified}", entry.key))
            ),
            size,
            file_name,
            file,
            slot,
            slots: Arc::clone(&self.download_slots),
        }))
    }

    /// Write a small object atomically.
    pub async fn put_file(&self, key: &str, bytes: &[u8]) -> Result<(), anyhow::Error> {
        let path = self.full_path_for_key(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| {
                format!("failed to create parent directory: {}", parent.display())
            })?;
        }
        let temp_path = path.with_file_name(format!("oore-upload-{}.tmp", Uuid::new_v4()));
        if let Err(error) = tokio::fs::write(&temp_path, bytes).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(error).with_context(|| format!("failed to write {}", temp_path.display()));
        }
        tokio::fs::rename(&temp_path, &path)
            .await
            .with_context(|| format!("failed to publish {}", path.display()))
    }

    /// Read a small object. `None` when it is missing or larger than
    /// `max_bytes`.
    pub async fn get_file(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, anyhow::Error> {
        let path = self.full_path_for_key(key)?;
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("failed to stat {}", path.display())),
        };
        if !metadata.is_file() || metadata.len() > max_bytes as u64 {
            return Ok(None);
        }
        let bytes = tokio::fs::read(&path)
            .await
            .with_context(|| format!("failed to read {}", path.display()))?;
        Ok((bytes.len() <= max_bytes).then_some(bytes))
    }

    /// Reads a file's size and, when asked, its SHA-256.
    pub async fn stored_file(
        &self,
        key: &str,
        with_sha256: bool,
    ) -> anyhow::Result<Option<StoredFile>> {
        let path = self.full_path_for_key(key)?;
        tokio::task::spawn_blocking(move || {
            let mut file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            let size = file.metadata()?.len();
            let sha256 = if with_sha256 {
                let mut hasher = Sha256::new();
                std::io::copy(&mut file, &mut hasher)?;
                Some(hex::encode(hasher.finalize()))
            } else {
                None
            };
            Ok(Some(StoredFile {
                size: i64::try_from(size).ok(),
                sha256,
            }))
        })
        .await?
        .with_context(|| format!("failed to read stored file: {key}"))
    }

    pub async fn delete_file(&self, key: &str) -> Result<(), anyhow::Error> {
        let path = self.full_path_for_key(key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e)
                .with_context(|| format!("failed to delete local artifact: {}", path.display())),
        }
    }
}

pub struct LocalDownloadPayload {
    pub file_name: String,
    pub size: u64,
    /// Names these exact bytes: another file, size or change time differs.
    pub etag: String,
    file: tokio::fs::File,
    slot: OwnedSemaphorePermit,
    slots: Arc<DownloadSlots>,
}

impl LocalDownloadPayload {
    /// Stream the bytes in `range`, which must lie inside the file. The body is
    /// shorter when the file shrinks or the client stalls, so the answer needs
    /// a `Content-Length` for the client to notice.
    pub async fn into_body(self, range: Range<u64>) -> std::io::Result<Body> {
        let Self {
            mut file,
            slot,
            slots,
            ..
        } = self;
        if range.start > 0 {
            file.seek(SeekFrom::Start(range.start)).await?;
        }
        let (sender, chunks) = mpsc::channel::<std::io::Result<Bytes>>(1);
        tokio::spawn(async move {
            let _slot = slot;
            let mut left = range.end - range.start;
            while left > 0 {
                let Some(room) = slots.room(&sender).await else {
                    return;
                };
                let mut chunk = vec![0_u8; left.min(LOCAL_DOWNLOAD_CHUNK_BYTES as u64) as usize];
                match file.read(&mut chunk).await {
                    Ok(0) => return,
                    Ok(read) => {
                        chunk.truncate(read);
                        left -= read as u64;
                        room.send(Ok(Bytes::from(chunk)));
                    }
                    Err(error) => {
                        room.send(Err(error));
                        return;
                    }
                }
            }
        });
        Ok(Body::from_stream(ReceiverStream::new(chunks)))
    }
}

#[tokio::test]
async fn local_download_links_preserve_origin_and_token_checks() {
    let directory = std::env::temp_dir().join(format!("oore-download-{}", uuid::Uuid::new_v4()));
    let client = LocalStorageClient::new(directory.clone(), None).unwrap();
    std::fs::write(directory.join("app.apk"), b"apk content").unwrap();
    let direct = client.generate_download_url("app.apk", 60).await;
    let install = client
        .generate_download_url_with_base("app.apk", 60, None, None)
        .await;
    assert!(direct.starts_with("/v1/artifacts/download/"));
    assert!(install.starts_with("/install/download/"));
    for link in [&direct, &install] {
        let token = link.rsplit('/').next().unwrap();
        let payload = client.handle_download(token).await.unwrap().unwrap();
        assert_eq!(
            axum::body::to_bytes(payload.into_body(0..11).await.unwrap(), 100)
                .await
                .unwrap()
                .as_ref(),
            b"apk content"
        );
    }
    let remote = client
        .generate_download_url_with_base(
            "app.apk",
            60,
            Some("https://files.example.com"),
            Some(("warpgate-ticket", "ticket")),
        )
        .await;
    assert!(remote.starts_with("https://files.example.com/install/download/"));
    assert!(remote.ends_with("?warpgate-ticket=ticket"));
    let expired = client.generate_download_url("app.apk", 0).await;
    assert!(
        client
            .handle_download(expired.rsplit('/').next().unwrap())
            .await
            .unwrap()
            .is_none()
    );
    assert!(client.handle_download("invalid").await.unwrap().is_none());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn download_slots_leave_open_files_for_the_rest() {
    for (open_files, slots) in [(0, 16), (256, 64), (512, 192), (4096, 192), (u64::MAX, 192)] {
        assert_eq!(download_slots_for(open_files), slots, "{open_files}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_stalled_download_ends_only_when_another_one_waits() {
    let slots = Arc::new(DownloadSlots::new(1));
    let held = slots.acquire().await.unwrap();
    let (sender, mut chunks) = mpsc::channel(1);
    sender.send(1).await.unwrap();

    // Paused for a day with a free slot for everyone else: it goes on.
    let paused = tokio::time::timeout(Duration::from_secs(86_400), slots.room(&sender)).await;
    assert!(paused.is_err());
    assert_eq!(chunks.recv().await, Some(1));
    slots.room(&sender).await.unwrap().send(2);

    let next = tokio::spawn({
        let slots = Arc::clone(&slots);
        async move { slots.acquire().await.unwrap() }
    });
    tokio::task::yield_now().await;
    assert_eq!(slots.waiting.load(Ordering::Relaxed), 1);
    // A slow client that still takes something keeps its slot.
    let slow = async {
        tokio::time::sleep(Duration::from_secs(100)).await;
        chunks.recv().await
    };
    let (room, taken) = tokio::join!(slots.room(&sender), slow);
    room.unwrap().send(3);
    assert_eq!(taken, Some(2));
    assert!(slots.room(&sender).await.is_none());
    drop(held);
    let _slot = next.await.unwrap();
    assert_eq!(slots.waiting.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_client_that_leaves_the_queue_no_longer_waits() {
    let slots = DownloadSlots::new(1);
    let _held = slots.acquire().await.unwrap();
    let mut waiting = Box::pin(slots.acquire());
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert_eq!(slots.waiting.load(Ordering::Relaxed), 1);
    drop(waiting);
    assert_eq!(slots.waiting.load(Ordering::Relaxed), 0);
}

#[derive(Clone)]
pub enum StorageBackend {
    Disabled,
    S3(StorageClient),
    Local(Arc<LocalStorageClient>),
}

impl StorageBackend {
    pub async fn generate_upload_url(
        &self,
        key: &str,
        ttl_secs: u64,
    ) -> Result<Option<String>, anyhow::Error> {
        match self {
            Self::Disabled => Ok(None),
            Self::S3(client) => client.generate_upload_url(key, ttl_secs).await.map(Some),
            Self::Local(client) => Ok(Some(client.generate_upload_url(key, ttl_secs).await)),
        }
    }

    pub async fn generate_download_url(
        &self,
        key: &str,
        ttl_secs: u64,
    ) -> Result<Option<String>, anyhow::Error> {
        match self {
            Self::Disabled => Ok(None),
            Self::S3(client) => client.generate_download_url(key, ttl_secs).await.map(Some),
            Self::Local(client) => Ok(Some(client.generate_download_url(key, ttl_secs).await)),
        }
    }

    pub async fn generate_download_url_with_base(
        &self,
        key: &str,
        ttl_secs: u64,
        public_base_url: Option<&str>,
        query_pair: Option<(&str, &str)>,
    ) -> Result<Option<String>, anyhow::Error> {
        match self {
            Self::Disabled => Ok(None),
            Self::S3(client) => client.generate_download_url(key, ttl_secs).await.map(Some),
            Self::Local(client) => Ok(Some(
                client
                    .generate_download_url_with_base(key, ttl_secs, public_base_url, query_pair)
                    .await,
            )),
        }
    }

    pub fn local_client(&self) -> Option<Arc<LocalStorageClient>> {
        match self {
            Self::Local(client) => Some(Arc::clone(client)),
            _ => None,
        }
    }

    /// Store a small object the daemon holds in memory, such as a feedback
    /// screenshot. Fails when storage is disabled.
    pub async fn put_object(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<(), anyhow::Error> {
        match self {
            Self::Disabled => anyhow::bail!("artifact storage is not configured"),
            Self::S3(client) => client.put_object(key, bytes, content_type).await,
            Self::Local(client) => client.put_file(key, &bytes).await,
        }
    }

    /// Read a small object into memory. `None` when storage is disabled, or
    /// the object is missing or larger than `max_bytes`.
    pub async fn get_object(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, anyhow::Error> {
        match self {
            Self::Disabled => Ok(None),
            Self::S3(client) => client.get_object(key, max_bytes).await,
            Self::Local(client) => client.get_file(key, max_bytes).await,
        }
    }

    /// Opens an object for reading, however large it is. `None` when it is
    /// missing. Fails while storage is off, when nobody can tell.
    pub async fn open_object(&self, key: &str) -> anyhow::Result<Option<std::fs::File>> {
        match self {
            Self::Disabled => anyhow::bail!("artifact storage is not configured"),
            Self::S3(client) => client.open_object(key).await,
            Self::Local(client) => match std::fs::File::open(client.full_path_for_key(key)?) {
                Ok(file) => Ok(Some(file)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error).with_context(|| format!("failed to open {key}")),
            },
        }
    }

    /// What is stored under `key`, or `None` for nothing. `with_sha256` reads
    /// the whole file, which only local storage can do here.
    pub async fn stored_file(
        &self,
        key: &str,
        with_sha256: bool,
    ) -> anyhow::Result<Option<StoredFile>> {
        match self {
            Self::Disabled => anyhow::bail!("artifact storage is not configured"),
            Self::S3(client) => Ok(client.stored_file(key).await),
            Self::Local(client) => client.stored_file(key, with_sha256).await,
        }
    }

    /// Delete an object. Fails while storage is off, so callers keep the record
    /// of a file that still exists.
    pub async fn delete_object(&self, key: &str) -> Result<(), anyhow::Error> {
        match self {
            Self::Disabled => anyhow::bail!("artifact storage is not configured"),
            Self::S3(client) => client.delete_object(key).await,
            Self::Local(client) => client.delete_file(key).await,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EffectiveStorageConfig {
    pub provider: ArtifactStorageProvider,
    pub source: ArtifactStorageSource,
    pub local_base_dir: Option<String>,
    pub s3_bucket: Option<String>,
    pub s3_region: Option<String>,
    pub s3_endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub updated_at: Option<i64>,
}

impl EffectiveStorageConfig {
    pub fn to_public_settings(&self) -> ArtifactStorageSettings {
        ArtifactStorageSettings {
            provider: self.provider,
            local_base_dir: self.local_base_dir.clone(),
            s3_bucket: self.s3_bucket.clone(),
            s3_region: self.s3_region.clone(),
            s3_endpoint: self.s3_endpoint.clone(),
            has_access_key_id: self.access_key_id.as_ref().is_some_and(|v| !v.is_empty()),
            has_secret_access_key: self
                .secret_access_key
                .as_ref()
                .is_some_and(|v| !v.is_empty()),
            source: self.source,
            updated_at: self.updated_at,
        }
    }
}

fn default_local_artifacts_dir() -> PathBuf {
    resolve_oored_data_dir().map_or_else(
        |_| PathBuf::from("./oore/artifacts"),
        |root| root.join("artifacts"),
    )
}

pub fn build_backend_from_config(
    config: &EffectiveStorageConfig,
    public_base_url: Option<String>,
) -> anyhow::Result<StorageBackend> {
    match config.provider {
        ArtifactStorageProvider::Disabled => Ok(StorageBackend::Disabled),
        ArtifactStorageProvider::Local => {
            let base_dir = config
                .local_base_dir
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(default_local_artifacts_dir);
            let client = LocalStorageClient::new(base_dir, public_base_url)?;
            Ok(StorageBackend::Local(Arc::new(client)))
        }
        ArtifactStorageProvider::S3 | ArtifactStorageProvider::R2 => {
            let required = |value: &Option<String>, name: &str| {
                value
                    .clone()
                    .filter(|v| !v.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("{name} is required"))
            };
            let bucket = required(&config.s3_bucket, "s3_bucket")?;
            let access_key_id = required(&config.access_key_id, "access_key_id")?;
            let secret_access_key = required(&config.secret_access_key, "secret_access_key")?;
            let region = config
                .s3_region
                .clone()
                .unwrap_or_else(|| "us-east-1".to_string());

            let storage_config = StorageConfig {
                provider: config.provider,
                endpoint: config.s3_endpoint.clone(),
                bucket,
                region,
                access_key_id,
                secret_access_key,
            };

            Ok(StorageBackend::S3(StorageClient::new(storage_config)?))
        }
    }
}

pub async fn load_effective_config(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
) -> anyhow::Result<EffectiveStorageConfig> {
    let row = sqlx::query(
        "SELECT provider, local_base_dir, s3_bucket, s3_region, s3_endpoint, \
         s3_access_key_encrypted, s3_secret_key_encrypted, updated_at \
         FROM artifact_storage_settings WHERE id = 1",
    )
    .fetch_optional(pool)
    .await
    .context("failed to load artifact storage settings")?;

    if let Some(row) = row {
        let provider_str: String = row.get("provider");
        let provider =
            ArtifactStorageProvider::from_str(&provider_str).map_err(|e| anyhow::anyhow!(e))?;

        let access_key_id = match row.get::<Option<String>, _>("s3_access_key_encrypted") {
            Some(encrypted) => Some(
                crypto::decrypt(&encrypted, encryption_key)
                    .context("failed to decrypt s3 access key")?,
            ),
            None => None,
        };

        let secret_access_key = match row.get::<Option<String>, _>("s3_secret_key_encrypted") {
            Some(encrypted) => Some(
                crypto::decrypt(&encrypted, encryption_key)
                    .context("failed to decrypt s3 secret key")?,
            ),
            None => None,
        };

        return Ok(EffectiveStorageConfig {
            provider,
            source: ArtifactStorageSource::Database,
            local_base_dir: row.get("local_base_dir"),
            s3_bucket: row.get("s3_bucket"),
            s3_region: row.get("s3_region"),
            s3_endpoint: row.get("s3_endpoint"),
            access_key_id,
            secret_access_key,
            updated_at: row.get("updated_at"),
        });
    }

    if let Ok(config) = s3_config_from_env() {
        return Ok(config);
    }

    Ok(EffectiveStorageConfig {
        provider: ArtifactStorageProvider::Local,
        source: ArtifactStorageSource::Default,
        local_base_dir: Some(default_local_artifacts_dir().to_string_lossy().to_string()),
        s3_bucket: None,
        s3_region: None,
        s3_endpoint: None,
        access_key_id: None,
        secret_access_key: None,
        updated_at: None,
    })
}

/// S3 settings from environment variables.
///
/// Required: `OORE_S3_BUCKET`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`.
/// Optional: `OORE_S3_ENDPOINT` (for MinIO/custom), `OORE_S3_REGION` (default: "us-east-1").
fn s3_config_from_env() -> Result<EffectiveStorageConfig, std::env::VarError> {
    Ok(EffectiveStorageConfig {
        provider: ArtifactStorageProvider::S3,
        source: ArtifactStorageSource::Environment,
        local_base_dir: None,
        s3_bucket: Some(std::env::var("OORE_S3_BUCKET")?),
        s3_region: Some(
            std::env::var("OORE_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string()),
        ),
        s3_endpoint: std::env::var("OORE_S3_ENDPOINT").ok(),
        access_key_id: Some(std::env::var("AWS_ACCESS_KEY_ID")?),
        secret_access_key: Some(std::env::var("AWS_SECRET_ACCESS_KEY")?),
        updated_at: None,
    })
}

pub async fn load_backend(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    public_base_url: Option<String>,
) -> StorageBackend {
    match load_effective_config(pool, encryption_key).await {
        Ok(cfg) => match build_backend_from_config(&cfg, public_base_url) {
            Ok(backend) => backend,
            Err(e) => {
                error!(error = %e, "failed to build artifact storage backend; using disabled backend");
                StorageBackend::Disabled
            }
        },
        Err(e) => {
            warn!(error = %e, "failed to load artifact storage config; using disabled backend");
            StorageBackend::Disabled
        }
    }
}

#[tokio::test]
async fn s3_says_whether_an_upload_is_there_and_how_large() {
    use axum::http::StatusCode;
    let app = axum::Router::new().fallback(|request: axum::extract::Request| async move {
        assert_eq!(request.method(), "HEAD");
        match request.uri().path() {
            "/files/there" => (StatusCode::OK, [("content-length", "7")]),
            "/files/hidden" => (StatusCode::FORBIDDEN, [("content-length", "0")]),
            "/files/silent" => std::future::pending().await,
            _ => (StatusCode::NOT_FOUND, [("content-length", "0")]),
        }
    });
    let port = crate::store::test_db::serve(app).await;
    let client = StorageClient::new(StorageConfig {
        provider: ArtifactStorageProvider::S3,
        endpoint: Some(format!("http://127.0.0.1:{port}")),
        bucket: "files".to_string(),
        region: "auto".to_string(),
        access_key_id: "id".to_string(),
        secret_access_key: "secret".to_string(),
    })
    .unwrap();

    let there = client.stored_file("there").await.unwrap();
    assert_eq!(there.size, Some(7));
    assert!(client.stored_file("gone").await.is_none());
    // No answer is not the same as not there.
    for unclear in ["hidden", "silent"] {
        let stored = client.stored_file(unclear).await.unwrap();
        assert_eq!(stored.size, None, "{unclear}");
    }
}
