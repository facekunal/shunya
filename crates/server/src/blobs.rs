//! Content store: file contents on local disk, addressed by their SHA-256 hash.
//!
//! A blob lives at `<data dir>/blobs/ab/cd/<hash>`, where `ab` and `cd` are the first
//! two pairs of hex digits. A blob is written to a temporary file under `blobs/tmp`,
//! synced, and then hard-linked into place, so a file at its final path always holds
//! the complete, synced bytes. A reply that says a blob is stored is sent only after
//! the directories that name it are synced too.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use sha2::{Digest, Sha256};
use shunya_api::{
    MAX_BLOB_SIZE, MAX_MISSING_HASHES, MissingBlobsRequest, MissingBlobsResponse, blob_errors,
    is_valid_hash,
};

use crate::AppState;
use crate::error::ApiError;

/// Temporary files older than this are left over from a crash, and are deleted at start-up.
/// A younger one may belong to another server process sharing the data directory.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

/// How many hashes [`BlobStore`] remembers as durable before it starts over.
const DURABLE_CACHE_LIMIT: usize = 1_000_000;

/// What [`BlobStore::put`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutOutcome {
    Created,
    AlreadyPresent,
}

#[derive(Debug)]
pub enum PutError {
    /// The bytes do not hash to the given hash. Nothing was stored.
    HashMismatch {
        actual: String,
    },
    Io(io::Error),
}

impl From<io::Error> for PutError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub struct BlobStore {
    root: PathBuf,
    tmp: PathBuf,
    /// Hashes whose final path, and every directory above it, are known to be synced.
    /// Another process may link a blob and not yet have synced its directory, so a
    /// blob that merely exists is not enough: see [`BlobStore::make_durable`].
    durable_blobs: Mutex<HashSet<String>>,
    /// `ab/cd` directories whose own entries, up to the data directory, are synced.
    durable_dirs: Mutex<HashSet<String>>,
}

impl BlobStore {
    /// Creates the store's directories under `data_dir` if needed.
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        let root = data_dir.join("blobs");
        let tmp = root.join("tmp");
        fs::create_dir_all(&tmp)?;
        sync_dir(data_dir)?;
        sync_dir(&root)?;
        remove_stale_temp_files(&tmp);
        Ok(Self {
            root,
            tmp,
            durable_blobs: Mutex::new(HashSet::new()),
            durable_dirs: Mutex::new(HashSet::new()),
        })
    }

    fn fan_out(hash: &str) -> (&str, &str) {
        (&hash[0..2], &hash[2..4])
    }

    /// The final path of a blob. `hash` must be valid.
    pub fn path(&self, hash: &str) -> PathBuf {
        let (ab, cd) = Self::fan_out(hash);
        self.root.join(ab).join(cd).join(hash)
    }

    /// Stores `bytes` under `hash`. Returns only once the blob is durable.
    pub fn put(&self, hash: &str, bytes: &[u8]) -> Result<PutOutcome, PutError> {
        debug_assert!(is_valid_hash(hash));
        let actual = hex::encode(Sha256::digest(bytes));
        if actual != hash {
            return Err(PutError::HashMismatch { actual });
        }
        let path = self.path(hash);
        if path.exists() {
            self.make_durable(hash)?;
            return Ok(PutOutcome::AlreadyPresent);
        }
        let dir = path.parent().expect("a blob path has a parent");
        fs::create_dir_all(dir)?;

        // Dropping `temp` deletes its temporary name, also when this function fails.
        let mut temp = tempfile::Builder::new()
            .prefix("upload-")
            .tempfile_in(&self.tmp)?;
        temp.as_file_mut().write_all(bytes)?;
        temp.as_file().sync_all()?;
        // A link, unlike a rename, fails if the target exists, so of several concurrent
        // uploads of the same bytes exactly one reports that it created the blob.
        let outcome = match fs::hard_link(temp.path(), &path) {
            Ok(()) => PutOutcome::Created,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                PutOutcome::AlreadyPresent
            }
            Err(error) => return Err(error.into()),
        };
        drop(temp);
        self.make_durable(hash)?;
        Ok(outcome)
    }

    /// The bytes of a blob, or `None` if it is not stored.
    pub fn get(&self, hash: &str) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.path(hash)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Whether a blob is stored, and its size. A blob reported as present is durable,
    /// so the commit engine may let a change refer to it.
    pub fn stat(&self, hash: &str) -> io::Result<Option<u64>> {
        debug_assert!(is_valid_hash(hash));
        match fs::metadata(self.path(hash)) {
            Ok(metadata) => {
                self.make_durable(hash)?;
                Ok(Some(metadata.len()))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Syncs the directory entries that lead to an existing blob, unless this process
    /// already has. The blob's bytes were synced before it was linked into place.
    fn make_durable(&self, hash: &str) -> io::Result<()> {
        if lock(&self.durable_blobs).contains(hash) {
            return Ok(());
        }
        let (ab, cd) = Self::fan_out(hash);
        sync_dir(&self.root.join(ab).join(cd))?;
        let key = format!("{ab}/{cd}");
        if !lock(&self.durable_dirs).contains(&key) {
            // `ab/cd` or `ab` may have just been created, by this or another process.
            sync_dir(&self.root.join(ab))?;
            sync_dir(&self.root)?;
            lock(&self.durable_dirs).insert(key);
        }
        let mut durable = lock(&self.durable_blobs);
        if durable.len() >= DURABLE_CACHE_LIMIT {
            durable.clear();
        }
        durable.insert(hash.to_owned());
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // The sets hold no invariant a panic could break.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn remove_stale_temp_files(tmp: &Path) {
    let Ok(entries) = fs::read_dir(tmp) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|modified| {
                now.duration_since(modified)
                    .is_ok_and(|age| age > STALE_TEMP_AGE)
            });
        if old && let Err(error) = fs::remove_file(entry.path()) {
            tracing::warn!(%error, path = %entry.path().display(), "cannot remove stale temporary file");
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/blobs/missing", post(missing))
        .route(
            "/v1/blobs/{hash}",
            get(download)
                .put(upload)
                // Allow exactly the maximum; the extractor rejects anything larger with 413.
                .layer(DefaultBodyLimit::max(MAX_BLOB_SIZE)),
        )
}

fn check_hash(hash: &str) -> Result<(), ApiError> {
    if is_valid_hash(hash) {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            blob_errors::INVALID_HASH,
            format!("not a lowercase hex SHA-256 hash: {hash:?}"),
        ))
    }
}

/// Runs blocking file system work off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ApiError::internal("blob task failed", error))
}

async fn upload(
    State(store): State<Arc<BlobStore>>,
    UrlPath(hash): UrlPath<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<StatusCode, ApiError> {
    check_hash(&hash)?;
    let bytes = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                blob_errors::TOO_LARGE,
                format!("a blob may be at most {MAX_BLOB_SIZE} bytes"),
            )
        } else {
            ApiError::bad_request("invalid_body", rejection.body_text())
        }
    })?;
    let outcome = blocking(move || store.put(&hash, &bytes)).await?;
    match outcome {
        Ok(PutOutcome::Created) => Ok(StatusCode::CREATED),
        Ok(PutOutcome::AlreadyPresent) => Ok(StatusCode::OK),
        Err(PutError::HashMismatch { actual }) => Err(ApiError::bad_request(
            blob_errors::HASH_MISMATCH,
            format!("the bytes hash to {actual}"),
        )),
        Err(PutError::Io(error)) => Err(ApiError::internal("cannot store blob", error)),
    }
}

async fn download(
    State(store): State<Arc<BlobStore>>,
    UrlPath(hash): UrlPath<String>,
) -> Result<Response, ApiError> {
    check_hash(&hash)?;
    let found = blocking(move || store.get(&hash))
        .await?
        .map_err(|error| ApiError::internal("cannot read blob", error))?;
    match found {
        Some(bytes) => {
            Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
        }
        None => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            blob_errors::NOT_FOUND,
            "no blob with this hash",
        )),
    }
}

async fn missing(
    State(store): State<Arc<BlobStore>>,
    Json(request): Json<MissingBlobsRequest>,
) -> Result<Json<MissingBlobsResponse>, ApiError> {
    if request.hashes.len() > MAX_MISSING_HASHES {
        return Err(ApiError::bad_request(
            blob_errors::TOO_MANY_HASHES,
            format!("at most {MAX_MISSING_HASHES} hashes per request"),
        ));
    }
    for hash in &request.hashes {
        check_hash(hash)?;
    }
    let missing = blocking(move || -> io::Result<Vec<String>> {
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for hash in request.hashes {
            if seen.insert(hash.clone()) && store.stat(&hash)?.is_none() {
                missing.push(hash);
            }
        }
        Ok(missing)
    })
    .await?
    .map_err(|error| ApiError::internal("cannot check blobs", error))?;
    Ok(Json(MissingBlobsResponse { missing }))
}
