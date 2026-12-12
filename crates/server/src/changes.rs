//! `POST /v1/changes` and `GET /v1/head`: checks a change, queues it for the committer and
//! waits for the outcome.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Serialize;
use sha2::{Digest, Sha256};
use shunya_api::{
    ChangeRequest, Conflict, ErrorResponse, MAX_OPS, Op, RevResponse, ancestors, change_errors,
    check_path, is_valid_hash,
};
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot};

use crate::AppState;
use crate::blobs::BlobStore;
use crate::error::ApiError;

/// Largest request body: 10,000 operations on paths of up to 4 KiB, with room to spare.
const MAX_BODY: usize = 64 * 1024 * 1024;

/// How long a request waits for the committer before reporting the outcome as unknown.
const COMMIT_TIMEOUT: Duration = Duration::from_secs(30);

/// A change that passed every check that does not depend on history.
#[derive(Debug)]
pub struct CheckedChange {
    pub base_rev: i64,
    /// The key in canonical form: lowercase and hyphenated.
    pub idempotency_key: String,
    pub author: String,
    pub message: String,
    pub ops: Vec<CheckedOp>,
    /// SHA-256 of the request without its key.
    pub digest: Vec<u8>,
    /// The operations as JSON, for the change log.
    pub ops_json: String,
}

#[derive(Debug)]
pub struct CheckedOp {
    pub path: String,
    /// `None` for a delete.
    pub put: Option<Blob>,
}

#[derive(Debug, Clone)]
pub struct Blob {
    pub hash: String,
    pub size: i64,
}

/// What became of a change.
#[derive(Debug)]
pub enum Outcome {
    /// Committed now, or earlier under the same key.
    Committed(i64),
    Conflict {
        head_rev: i64,
        conflicts: Vec<Conflict>,
    },
    KeyReused,
    /// A 400 that depends on history.
    Rejected(ApiError),
}

/// A change waiting for the committer, and where to send its outcome.
pub struct Queued {
    pub change: CheckedChange,
    pub reply: oneshot::Sender<Outcome>,
}

#[derive(Clone)]
pub struct CommitQueue(pub mpsc::Sender<Queued>);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/changes",
            post(submit).layer(DefaultBodyLimit::max(MAX_BODY)),
        )
        .route("/v1/head", get(head))
}

async fn head(State(pool): State<PgPool>) -> Result<Json<RevResponse>, ApiError> {
    let rev: i64 = sqlx::query_scalar("SELECT rev FROM head")
        .fetch_one(&pool)
        .await
        .map_err(|error| ApiError::internal("cannot read head", error))?;
    Ok(Json(RevResponse { rev: rev as u64 }))
}

async fn submit(
    State(queue): State<CommitQueue>,
    State(blobs): State<Arc<BlobStore>>,
    body: Bytes,
) -> Response {
    match submit_inner(queue, blobs, body).await {
        Ok(rev) => Json(RevResponse { rev: rev as u64 }).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn submit_inner(
    queue: CommitQueue,
    blobs: Arc<BlobStore>,
    body: Bytes,
) -> Result<i64, ApiError> {
    let request: ChangeRequest = serde_json::from_slice(&body).map_err(|error| {
        ApiError::bad_request(
            change_errors::INVALID_JSON,
            format!("invalid request: {error}"),
        )
    })?;
    let mut change = check(request)?;
    attach_blob_sizes(&mut change, blobs).await?;

    let (reply, outcome) = oneshot::channel();
    queue.0.try_send(Queued { change, reply }).map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            change_errors::QUEUE_FULL,
            "the commit queue is full; retry with the same idempotency key",
        )
    })?;
    let unknown = || {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            change_errors::OUTCOME_UNKNOWN,
            "the outcome is unknown; retry with the same idempotency key",
        )
    };
    let outcome = tokio::time::timeout(COMMIT_TIMEOUT, outcome)
        .await
        .map_err(|_| unknown())?
        // The committer dropped the reply: its transaction failed.
        .map_err(|_| unknown())?;
    match outcome {
        Outcome::Committed(rev) => Ok(rev),
        Outcome::Conflict {
            head_rev,
            conflicts,
        } => {
            let paths: Vec<&str> = conflicts.iter().map(|c| c.path.as_str()).collect();
            Err(ApiError {
                status: StatusCode::CONFLICT,
                body: Box::new(ErrorResponse {
                    error: change_errors::CONFLICT.to_owned(),
                    message: format!("conflicting paths: {}", paths.join(", ")),
                    head_rev: Some(head_rev as u64),
                    conflicts,
                    ..ErrorResponse::default()
                }),
            })
        }
        Outcome::KeyReused => Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            change_errors::IDEMPOTENCY_KEY_REUSED,
            "this idempotency key was used for a different change",
        )),
        Outcome::Rejected(error) => Err(error),
    }
}

/// The part of a request that its digest covers: everything except the key.
#[derive(Serialize)]
struct DigestInput<'a> {
    base_rev: u64,
    author: &'a str,
    message: &'a str,
    ops: &'a [Op],
}

/// Every check that does not depend on history or on stored blobs.
pub fn check(request: ChangeRequest) -> Result<CheckedChange, ApiError> {
    if request.ops.is_empty() {
        return Err(ApiError::bad_request(
            change_errors::EMPTY_CHANGE,
            "a change needs at least one operation",
        ));
    }
    if request.ops.len() > MAX_OPS {
        return Err(ApiError::bad_request(
            change_errors::TOO_MANY_OPS,
            format!("a change may have at most {MAX_OPS} operations"),
        ));
    }
    let base_rev = i64::try_from(request.base_rev).map_err(|_| {
        ApiError::bad_request(change_errors::BASE_REV_ABOVE_HEAD, "base_rev is above head")
    })?;
    let idempotency_key = uuid::Uuid::parse_str(&request.idempotency_key)
        .map_err(|_| {
            ApiError::bad_request(
                change_errors::INVALID_IDEMPOTENCY_KEY,
                "idempotency_key must be a UUID",
            )
        })?
        .hyphenated()
        .to_string();
    for (field, text) in [("author", &request.author), ("message", &request.message)] {
        // Postgres text cannot hold NUL.
        if text.contains('\0') {
            return Err(ApiError::bad_request(
                change_errors::INVALID_TEXT,
                format!("{field} contains a NUL character"),
            ));
        }
    }

    let mut invalid = Vec::new();
    let mut seen = HashSet::new();
    let mut duplicates = Vec::new();
    for op in &request.ops {
        let path = op.path();
        if check_path(path).is_err() {
            invalid.push(path.to_owned());
        } else if !seen.insert(path) {
            duplicates.push(path.to_owned());
        }
    }
    if !invalid.is_empty() {
        let reason = check_path(&invalid[0]).unwrap_err();
        return Err(ApiError::bad_request(
            change_errors::INVALID_PATH,
            format!("invalid path {:?}: {reason}", invalid[0]),
        )
        .with_paths(invalid));
    }
    if !duplicates.is_empty() {
        duplicates.sort();
        duplicates.dedup();
        return Err(ApiError::bad_request(
            change_errors::DUPLICATE_PATH,
            "a path may appear only once in a change",
        )
        .with_paths(duplicates));
    }

    let bad_hashes: Vec<String> = request
        .ops
        .iter()
        .filter_map(|op| match op {
            Op::Put { hash, .. } if !is_valid_hash(hash) => Some(hash.clone()),
            _ => None,
        })
        .collect();
    if !bad_hashes.is_empty() {
        return Err(ApiError::bad_request(
            change_errors::INVALID_HASH,
            "hashes must be lowercase hex SHA-256",
        )
        .with_hashes(bad_hashes));
    }

    // Puts are applied after deletes, so only two puts can collide: one below the other.
    let puts: HashSet<&str> = request
        .ops
        .iter()
        .filter(|op| matches!(op, Op::Put { .. }))
        .map(Op::path)
        .collect();
    let mut collisions: Vec<String> = puts
        .iter()
        .filter(|path| ancestors(path).any(|a| puts.contains(a)))
        .map(|path| path.to_string())
        .collect();
    if !collisions.is_empty() {
        collisions.sort();
        return Err(ApiError::bad_request(
            change_errors::PATH_COLLISION,
            "the change puts a file below another file it puts",
        )
        .with_paths(collisions));
    }

    let digest = Sha256::digest(
        serde_json::to_vec(&DigestInput {
            base_rev: request.base_rev,
            author: &request.author,
            message: &request.message,
            ops: &request.ops,
        })
        .expect("serialize a change"),
    )
    .to_vec();
    let ops_json = serde_json::to_string(&request.ops).expect("serialize operations");
    let ops = request
        .ops
        .into_iter()
        .map(|op| match op {
            Op::Put { path, hash } => CheckedOp {
                path,
                put: Some(Blob { hash, size: 0 }),
            },
            Op::Delete { path } => CheckedOp { path, put: None },
        })
        .collect();
    Ok(CheckedChange {
        base_rev,
        idempotency_key,
        author: request.author,
        message: request.message,
        ops,
        digest,
        ops_json,
    })
}

/// Checks that every blob the change puts is stored, and records its size.
async fn attach_blob_sizes(
    change: &mut CheckedChange,
    blobs: Arc<BlobStore>,
) -> Result<(), ApiError> {
    let hashes: Vec<String> = change
        .ops
        .iter()
        .filter_map(|op| op.put.as_ref().map(|blob| blob.hash.clone()))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let sizes = tokio::task::spawn_blocking(move || {
        hashes
            .into_iter()
            .map(|hash| blobs.stat(&hash).map(|size| (hash, size)))
            .collect::<std::io::Result<HashMap<String, Option<u64>>>>()
    })
    .await
    .map_err(|error| ApiError::internal("blob task failed", error))?
    .map_err(|error| ApiError::internal("cannot check blobs", error))?;

    let missing: BTreeMap<&str, ()> = sizes
        .iter()
        .filter(|(_, size)| size.is_none())
        .map(|(hash, _)| (hash.as_str(), ()))
        .collect();
    if !missing.is_empty() {
        return Err(ApiError::bad_request(
            change_errors::BLOB_NOT_UPLOADED,
            "upload these blobs before committing",
        )
        .with_hashes(missing.keys().map(|h| h.to_string()).collect()));
    }
    for op in &mut change.ops {
        if let Some(blob) = &mut op.put {
            blob.size = sizes[&blob.hash].expect("checked above") as i64;
        }
    }
    Ok(())
}
