//! The read API: `GET /v1/tree`, `GET /v1/diff` and `GET /v1/log`.
//!
//! Every read is of a fixed revision, which the reply names, so a client can pin it for
//! later pages. History at or below head never changes, so pages of one revision stay
//! consistent while new changes commit. Each query is an index range scan: see the
//! `sql` module, and the plan checks in `tests/read.rs`.

use axum::Json;
use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::routing::get;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use shunya_api::{
    DiffEntry, DiffResponse, Kind, LogEntry, LogResponse, TreeEntry, TreeResponse, check_path,
    read_errors,
};
use sqlx::PgPool;

use crate::AppState;
use crate::error::ApiError;

const DEFAULT_TREE_LIMIT: u64 = 1000;
const MAX_TREE_LIMIT: u64 = 10_000;
const DEFAULT_LOG_LIMIT: u64 = 100;
const MAX_LOG_LIMIT: u64 = 1000;
/// Most `prefix` parameters in one diff.
const MAX_PREFIXES: usize = 1000;

/// The queries, public so that tests can check their plans.
pub mod sql {
    /// The version of one path current at a revision: $1 path, $2 rev.
    pub const ENTRY: &str = "SELECT kind, hash, size, valid_to FROM tree_entries
        WHERE path = $1 AND valid_from <= $2
        ORDER BY valid_from DESC LIMIT 1";

    /// One page of a directory's children: $1 directory, $2 after this name, $3 rev,
    /// $4 limit.
    pub const CHILDREN: &str = "SELECT path, kind, hash, size FROM tree_entries
        WHERE parent = $1 AND name > $2 AND valid_from <= $3 AND valid_to > $3
        ORDER BY name LIMIT $4";

    /// One page of everything below a directory: $1 directory, $2 after this path,
    /// $3 rev, $4 limit.
    pub const DESCENDANTS: &str = "SELECT path, kind, hash, size FROM tree_entries
        WHERE path >= $1 || '/' AND path < $1 || '0' AND path > $2
          AND valid_from <= $3 AND valid_to > $3
        ORDER BY path LIMIT $4";

    /// One page of the whole tree: $1 after this path, $2 rev, $3 limit.
    pub const ALL_DESCENDANTS: &str = "SELECT path, kind, hash, size FROM tree_entries
        WHERE path > $1 AND valid_from <= $2 AND valid_to > $2
        ORDER BY path LIMIT $3";

    /// The state at `to` of a changed path, joined to a page of changed paths.
    /// A path's newest version at or before `to`: a file if it is still current then.
    const STATE_AT_TO: &str = "LEFT JOIN LATERAL (
            SELECT CASE WHEN t.valid_to > $TO THEN t.hash END AS hash,
                   CASE WHEN t.valid_to > $TO THEN t.size END AS size
            FROM tree_entries t
            WHERE t.path = c.path AND t.valid_from <= $TO
            ORDER BY t.valid_from DESC LIMIT 1
        ) t ON true";

    /// One page of files changed in (from, to] below any of some prefixes:
    /// $1 prefixes, $2 from, $3 to, $4 after this path, $5 limit.
    pub fn diff_prefixed() -> String {
        format!(
            "SELECT c.path, t.hash, t.size FROM (
                SELECT DISTINCT p.path FROM unnest($1::text[]) AS q(prefix)
                CROSS JOIN LATERAL (
                    SELECT DISTINCT path FROM change_files
                    WHERE (path = q.prefix OR (path >= q.prefix || '/' AND path < q.prefix || '0'))
                      AND path > $4 AND rev > $2 AND rev <= $3
                    ORDER BY path LIMIT $5
                ) p
                ORDER BY p.path LIMIT $5
            ) c
            {}
            ORDER BY c.path",
            STATE_AT_TO.replace("$TO", "$3")
        )
    }

    /// One page of all files changed in (from, to]: $1 from, $2 to, $3 after this path,
    /// $4 limit.
    pub fn diff_all() -> String {
        format!(
            "SELECT c.path, t.hash, t.size FROM (
                SELECT DISTINCT path FROM change_files
                WHERE rev > $1 AND rev <= $2 AND path > $3
                ORDER BY path LIMIT $4
            ) c
            {}
            ORDER BY c.path",
            STATE_AT_TO.replace("$TO", "$2")
        )
    }

    const LOG_COLUMNS: &str = "c.rev, c.base_rev, c.author, c.message,
        to_char(c.committed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
        ARRAY(SELECT o.op->>'path' FROM jsonb_array_elements(c.ops) WITH ORDINALITY AS o(op, n)
              ORDER BY o.n)";

    /// One page of the whole log, newest first: $1 before this rev, $2 limit.
    pub fn log_all() -> String {
        format!("SELECT {LOG_COLUMNS} FROM changes c WHERE c.rev < $1 ORDER BY c.rev DESC LIMIT $2")
    }

    /// One page of the changes that touched a path or anything below it, newest first:
    /// $1 path, $2 before this rev, $3 limit.
    pub fn log_path() -> String {
        // The LIMIT in the lateral keeps it a per-row primary key lookup.
        format!(
            "SELECT {LOG_COLUMNS} FROM (
                SELECT rev FROM (
                    (SELECT rev FROM change_files WHERE path = $1 AND rev < $2
                     ORDER BY rev DESC LIMIT $3)
                    UNION
                    (SELECT rev FROM change_dirs WHERE dir = $1 AND rev < $2
                     ORDER BY rev DESC LIMIT $3)
                ) u
                ORDER BY rev DESC LIMIT $3
            ) r
            CROSS JOIN LATERAL (SELECT * FROM changes WHERE changes.rev = r.rev LIMIT 1) c
            ORDER BY c.rev DESC"
        )
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/tree", get(tree))
        .route("/v1/diff", get(diff))
        .route("/v1/log", get(log))
}

/// Query parameters, which may repeat.
struct Params(Vec<(String, String)>);

impl Params {
    fn parse(raw: Option<String>, known: &[&str]) -> Result<Self, ApiError> {
        let pairs: Vec<(String, String)> =
            form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
                .into_owned()
                .collect();
        if let Some((name, _)) = pairs
            .iter()
            .find(|(name, _)| !known.contains(&name.as_str()))
        {
            return Err(invalid_query(format!("unknown parameter {name:?}")));
        }
        Ok(Self(pairs))
    }

    fn all(&self, name: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn one(&self, name: &str) -> Result<Option<&str>, ApiError> {
        match self.all(name)[..] {
            [] => Ok(None),
            [value] => Ok(Some(value)),
            _ => Err(invalid_query(format!("{name} given more than once"))),
        }
    }

    fn number(&self, name: &str) -> Result<Option<u64>, ApiError> {
        self.one(name)?
            .map(|v| {
                v.parse::<u64>()
                    .map_err(|_| invalid_query(format!("{name} must be a non-negative integer")))
            })
            .transpose()
    }

    fn flag(&self, name: &str) -> Result<bool, ApiError> {
        match self.one(name)? {
            None | Some("false") | Some("0") => Ok(false),
            Some("" | "true" | "1") => Ok(true),
            Some(_) => Err(invalid_query(format!("{name} must be true or false"))),
        }
    }

    fn limit(&self, default: u64, max: u64) -> Result<i64, ApiError> {
        match self.number("limit")? {
            None => Ok(default as i64),
            Some(n) if (1..=max).contains(&n) => Ok(n as i64),
            Some(_) => Err(invalid_query(format!("limit must be between 1 and {max}"))),
        }
    }

    fn cursor<T: DeserializeOwned>(&self) -> Result<Option<T>, ApiError> {
        self.one("cursor")?.map(decode_cursor).transpose()
    }
}

fn invalid_query(message: String) -> ApiError {
    ApiError::bad_request(read_errors::INVALID_QUERY, message)
}

fn checked_path(path: &str) -> Result<&str, ApiError> {
    if path.is_empty() {
        return Ok(path);
    }
    check_path(path).map_err(|reason| {
        ApiError::bad_request(read_errors::INVALID_PATH, format!("{path:?}: {reason}"))
            .with_paths(vec![path.to_owned()])
    })?;
    Ok(path)
}

/// Cursors are opaque to clients: hex-encoded JSON.
fn encode_cursor(cursor: &impl Serialize) -> String {
    hex::encode(serde_json::to_vec(cursor).expect("serialize a cursor"))
}

fn decode_cursor<T: DeserializeOwned>(text: &str) -> Result<T, ApiError> {
    hex::decode(text)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| ApiError::bad_request(read_errors::INVALID_CURSOR, "invalid cursor"))
}

fn cursor_mismatch() -> ApiError {
    ApiError::bad_request(
        read_errors::INVALID_CURSOR,
        "the cursor belongs to a different query",
    )
}

async fn head(pool: &PgPool) -> Result<i64, ApiError> {
    sqlx::query_scalar("SELECT rev FROM head")
        .fetch_one(pool)
        .await
        .map_err(db_error)
}

fn db_error(error: sqlx::Error) -> ApiError {
    ApiError::internal("read query failed", error)
}

/// `rev`, or head if absent. A revision above head is an error.
async fn resolve(pool: &PgPool, name: &str, rev: Option<u64>) -> Result<i64, ApiError> {
    let head = head(pool).await?;
    match rev {
        None => Ok(head),
        Some(rev) if rev <= head as u64 => Ok(rev as i64),
        Some(rev) => Err(ApiError::bad_request(
            read_errors::REV_ABOVE_HEAD,
            format!("{name} {rev} is above head {head}"),
        )),
    }
}

type EntryRow = (String, String, Option<String>, Option<i64>);

fn tree_entry((path, kind, hash, size): EntryRow) -> TreeEntry {
    TreeEntry {
        path,
        kind: if kind == "file" {
            Kind::File
        } else {
            Kind::Dir
        },
        hash,
        size: size.map(|s| s as u64),
    }
}

#[derive(Serialize, Deserialize)]
struct TreeCursor {
    rev: u64,
    path: String,
    recursive: bool,
    /// The last name (children) or path (recursive) returned.
    after: String,
}

async fn tree(
    State(pool): State<PgPool>,
    RawQuery(query): RawQuery,
) -> Result<Json<TreeResponse>, ApiError> {
    let params = Params::parse(query, &["path", "rev", "recursive", "limit", "cursor"])?;
    let path = checked_path(params.one("path")?.unwrap_or(""))?;
    let recursive = params.flag("recursive")?;
    let limit = params.limit(DEFAULT_TREE_LIMIT, MAX_TREE_LIMIT)?;
    let cursor: Option<TreeCursor> = params.cursor()?;
    let mut rev = params.number("rev")?;
    if let Some(cursor) = &cursor {
        if cursor.path != path
            || cursor.recursive != recursive
            || rev.is_some_and(|r| r != cursor.rev)
        {
            return Err(cursor_mismatch());
        }
        rev = Some(cursor.rev);
    }
    let rev = resolve(&pool, "rev", rev).await?;

    if !path.is_empty() {
        let entry: Option<(String, Option<String>, Option<i64>, i64)> = sqlx::query_as(sql::ENTRY)
            .bind(path)
            .bind(rev)
            .fetch_optional(&pool)
            .await
            .map_err(db_error)?;
        match entry {
            Some((kind, hash, size, valid_to)) if valid_to > rev => {
                if kind == "file" {
                    return Ok(Json(TreeResponse {
                        rev: rev as u64,
                        entries: vec![tree_entry((path.to_owned(), kind, hash, size))],
                        next_cursor: None,
                    }));
                }
            }
            _ => {
                return Err(ApiError::new(
                    StatusCode::NOT_FOUND,
                    read_errors::NOT_FOUND,
                    format!("{path:?} does not exist at revision {rev}"),
                ));
            }
        }
    }

    let after = cursor.map(|c| c.after).unwrap_or_default();
    // One extra row tells whether there is another page.
    let fetch = limit + 1;
    let rows: Vec<EntryRow> = match (recursive, path.is_empty()) {
        (false, _) => {
            sqlx::query_as(sql::CHILDREN)
                .bind(path)
                .bind(&after)
                .bind(rev)
                .bind(fetch)
                .fetch_all(&pool)
                .await
        }
        (true, false) => {
            sqlx::query_as(sql::DESCENDANTS)
                .bind(path)
                .bind(&after)
                .bind(rev)
                .bind(fetch)
                .fetch_all(&pool)
                .await
        }
        (true, true) => {
            sqlx::query_as(sql::ALL_DESCENDANTS)
                .bind(&after)
                .bind(rev)
                .bind(fetch)
                .fetch_all(&pool)
                .await
        }
    }
    .map_err(db_error)?;

    let mut entries: Vec<TreeEntry> = rows.into_iter().map(tree_entry).collect();
    let next_cursor = if entries.len() as i64 > limit {
        entries.truncate(limit as usize);
        let last = &entries.last().expect("limit is at least 1").path;
        let after = if recursive {
            last.clone()
        } else {
            last.rsplit('/').next().unwrap_or(last).to_owned()
        };
        Some(encode_cursor(&TreeCursor {
            rev: rev as u64,
            path: path.to_owned(),
            recursive,
            after,
        }))
    } else {
        None
    };
    Ok(Json(TreeResponse {
        rev: rev as u64,
        entries,
        next_cursor,
    }))
}

#[derive(Serialize, Deserialize)]
struct DiffCursor {
    from: u64,
    to: u64,
    prefixes: Vec<String>,
    after: String,
}

async fn diff(
    State(pool): State<PgPool>,
    RawQuery(query): RawQuery,
) -> Result<Json<DiffResponse>, ApiError> {
    let params = Params::parse(query, &["from", "to", "prefix", "limit", "cursor"])?;
    let from = params
        .number("from")?
        .ok_or_else(|| invalid_query("from is required".into()))?;
    let mut prefixes: Vec<String> = Vec::new();
    for prefix in params.all("prefix") {
        prefixes.push(checked_path(prefix)?.to_owned());
    }
    if prefixes.len() > MAX_PREFIXES {
        return Err(invalid_query(format!("at most {MAX_PREFIXES} prefixes")));
    }
    // The empty prefix is the whole repository.
    let whole = prefixes.is_empty() || prefixes.iter().any(String::is_empty);
    if whole {
        prefixes.clear();
    } else {
        prefixes.sort();
        prefixes.dedup();
    }
    let limit = params.limit(DEFAULT_TREE_LIMIT, MAX_TREE_LIMIT)?;
    let cursor: Option<DiffCursor> = params.cursor()?;
    let mut to = params.number("to")?;
    if let Some(cursor) = &cursor {
        if cursor.from != from || cursor.prefixes != prefixes || to.is_some_and(|t| t != cursor.to)
        {
            return Err(cursor_mismatch());
        }
        to = Some(cursor.to);
    }
    let to = resolve(&pool, "to", to).await?;
    if from as i64 > to || from > i64::MAX as u64 {
        return Err(invalid_query(format!("from {from} is above to {to}")));
    }
    let from = from as i64;
    let after = cursor.map(|c| c.after).unwrap_or_default();
    let fetch = limit + 1;

    let rows: Vec<(String, Option<String>, Option<i64>)> = if whole {
        sqlx::query_as(sqlx::AssertSqlSafe(sql::diff_all()))
            .bind(from)
            .bind(to)
            .bind(&after)
            .bind(fetch)
            .fetch_all(&pool)
            .await
    } else {
        sqlx::query_as(sqlx::AssertSqlSafe(sql::diff_prefixed()))
            .bind(&prefixes)
            .bind(from)
            .bind(to)
            .bind(&after)
            .bind(fetch)
            .fetch_all(&pool)
            .await
    }
    .map_err(db_error)?;

    let mut entries: Vec<DiffEntry> = rows
        .into_iter()
        .map(|(path, hash, size)| DiffEntry {
            path,
            // A directory now stands where the file was: the file is gone.
            size: hash.as_ref().and(size).map(|s| s as u64),
            hash,
        })
        .collect();
    let next_cursor = if entries.len() as i64 > limit {
        entries.truncate(limit as usize);
        Some(encode_cursor(&DiffCursor {
            from: from as u64,
            to: to as u64,
            prefixes,
            after: entries.last().expect("limit is at least 1").path.clone(),
        }))
    } else {
        None
    };
    Ok(Json(DiffResponse {
        from: from as u64,
        to: to as u64,
        entries,
        next_cursor,
    }))
}

async fn log(
    State(pool): State<PgPool>,
    RawQuery(query): RawQuery,
) -> Result<Json<LogResponse>, ApiError> {
    let params = Params::parse(query, &["path", "before", "limit"])?;
    let path = checked_path(params.one("path")?.unwrap_or(""))?;
    let limit = params.limit(DEFAULT_LOG_LIMIT, MAX_LOG_LIMIT)?;
    let head = head(&pool).await?;
    let before = match params.number("before")? {
        None => head + 1,
        Some(before) if before <= head as u64 + 1 => before as i64,
        Some(before) => {
            return Err(ApiError::bad_request(
                read_errors::REV_ABOVE_HEAD,
                format!("before {before} is above head {head} + 1"),
            ));
        }
    };
    let fetch = limit + 1;
    type LogRow = (i64, i64, String, String, String, Vec<String>);
    let rows: Vec<LogRow> = if path.is_empty() {
        sqlx::query_as(sqlx::AssertSqlSafe(sql::log_all()))
            .bind(before)
            .bind(fetch)
            .fetch_all(&pool)
            .await
    } else {
        sqlx::query_as(sqlx::AssertSqlSafe(sql::log_path()))
            .bind(path)
            .bind(before)
            .bind(fetch)
            .fetch_all(&pool)
            .await
    }
    .map_err(db_error)?;

    let mut entries: Vec<LogEntry> = rows
        .into_iter()
        .map(|(rev, base_rev, author, message, time, paths)| LogEntry {
            rev: rev as u64,
            base_rev: base_rev as u64,
            author,
            message,
            time,
            paths,
        })
        .collect();
    let next_before = if entries.len() as i64 > limit {
        entries.truncate(limit as usize);
        entries.last().map(|e| e.rev)
    } else {
        None
    };
    Ok(Json(LogResponse {
        rev: head as u64,
        entries,
        next_before,
    }))
}
