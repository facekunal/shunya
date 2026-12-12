//! Request and response types shared by the Shunya server and CLI.

use serde::{Deserialize, Serialize};

/// Largest file content the server stores: 16 MiB.
pub const MAX_BLOB_SIZE: usize = 16 * 1024 * 1024;

/// Most hashes one `POST /v1/blobs/missing` may ask about.
pub const MAX_MISSING_HASHES: usize = 10_000;

/// Whether `hash` is a SHA-256 digest written as 64 lowercase hex digits.
pub fn is_valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Body of `POST /v1/blobs/missing`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingBlobsRequest {
    pub hashes: Vec<String>,
}

/// Reply to `POST /v1/blobs/missing`: the requested hashes the server does not have,
/// in request order and without repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingBlobsResponse {
    pub missing: Vec<String>,
}

/// Body of every error reply. Fields other than `error` and `message` appear only
/// with the errors that use them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// A stable, machine-readable code, such as `hash_mismatch`.
    pub error: String,
    /// A human-readable explanation.
    #[serde(default)]
    pub message: String,
    /// The head revision, with `conflict`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_rev: Option<u64>,
    /// Every conflicting path, with `conflict`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<Conflict>,
    /// The paths at fault, with errors about particular paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// The hashes at fault, with `blob_not_uploaded`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hashes: Vec<String>,
}

/// Most operations in one change.
pub const MAX_OPS: usize = 10_000;
/// Longest path, in bytes.
pub const MAX_PATH_BYTES: usize = 4096;
/// Longest path segment, in bytes.
pub const MAX_SEGMENT_BYTES: usize = 255;

/// Checks a repository path: UTF-8, `/`-separated, relative and case-sensitive, with no
/// empty, `.`, `..` or `.shunya` segment, no backslash and no control character, at
/// most 4096 bytes long and 255 bytes per segment. Returns why it is invalid.
pub fn check_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("the path is empty".into());
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(format!("the path is longer than {MAX_PATH_BYTES} bytes"));
    }
    if path.contains('\\') {
        return Err("the path contains a backslash".into());
    }
    if path.chars().any(char::is_control) {
        return Err("the path contains a control character".into());
    }
    for segment in path.split('/') {
        match segment {
            "" => return Err("the path has an empty segment (or starts or ends with /)".into()),
            "." | ".." | ".shunya" => return Err(format!("the path has a {segment:?} segment")),
            _ if segment.len() > MAX_SEGMENT_BYTES => {
                return Err(format!(
                    "a segment is longer than {MAX_SEGMENT_BYTES} bytes"
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The proper ancestors of a valid path, nearest first: `a/b/c` gives `a/b`, `a`.
pub fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    let mut rest = path;
    std::iter::from_fn(move || {
        let cut = rest.rfind('/')?;
        rest = &rest[..cut];
        Some(rest)
    })
}

/// Whether `path` is `prefix` or below it. `src` covers `src/a` but not `src-old`.
/// The empty prefix covers everything.
pub fn is_under(path: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || (path.len() > prefix.len()
            && path.starts_with(prefix)
            && path.as_bytes()[prefix.len()] == b'/')
}

/// One operation of a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Op {
    /// Creates or replaces the file at `path` with the blob `hash`.
    Put { path: String, hash: String },
    /// Deletes the file at `path`.
    Delete { path: String },
}

impl Op {
    pub fn path(&self) -> &str {
        match self {
            Op::Put { path, .. } | Op::Delete { path } => path,
        }
    }
}

/// Body of `POST /v1/changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRequest {
    /// The revision the change was made against.
    pub base_rev: u64,
    /// A UUID chosen by the client. Retrying with the same key and body is safe.
    pub idempotency_key: String,
    pub author: String,
    pub message: String,
    pub ops: Vec<Op>,
}

/// Reply to a committed change, and to `GET /v1/head`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevResponse {
    pub rev: u64,
}

/// A path that stops a change from merging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub path: String,
    /// The revision that last created, replaced or deleted `path`.
    pub changed_rev: u64,
}

/// Error codes of `POST /v1/changes`.
pub mod change_errors {
    pub const INVALID_JSON: &str = "invalid_json";
    pub const INVALID_PATH: &str = "invalid_path";
    pub const INVALID_HASH: &str = "invalid_hash";
    pub const INVALID_IDEMPOTENCY_KEY: &str = "invalid_idempotency_key";
    pub const INVALID_TEXT: &str = "invalid_text";
    pub const EMPTY_CHANGE: &str = "empty_change";
    pub const TOO_MANY_OPS: &str = "too_many_ops";
    pub const DUPLICATE_PATH: &str = "duplicate_path";
    /// The change itself would make a path both a file and a directory.
    pub const PATH_COLLISION: &str = "path_collision";
    pub const BLOB_NOT_UPLOADED: &str = "blob_not_uploaded";
    pub const BASE_REV_ABOVE_HEAD: &str = "base_rev_above_head";
    pub const DELETE_OF_MISSING_FILE: &str = "delete_of_missing_file";
    pub const CONFLICT: &str = "conflict";
    pub const IDEMPOTENCY_KEY_REUSED: &str = "idempotency_key_reused";
    pub const QUEUE_FULL: &str = "queue_full";
    pub const OUTCOME_UNKNOWN: &str = "outcome_unknown";
}

/// Error codes of the content store.
pub mod blob_errors {
    pub const INVALID_HASH: &str = "invalid_hash";
    pub const HASH_MISMATCH: &str = "hash_mismatch";
    pub const TOO_LARGE: &str = "too_large";
    pub const TOO_MANY_HASHES: &str = "too_many_hashes";
    pub const NOT_FOUND: &str = "not_found";
}

/// What a tree entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Dir,
}

/// A file or directory, as listed by `GET /v1/tree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub path: String,
    pub kind: Kind,
    /// For files only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// For files only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Reply to `GET /v1/tree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeResponse {
    /// The revision listed. Later pages are of the same revision.
    pub rev: u64,
    /// Sorted by path, byte-wise.
    pub entries: Vec<TreeEntry>,
    /// Pass as `cursor` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// A file that changed between two revisions, and its state at the later one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: String,
    /// `None` if there is no file at `path` at the later revision.
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Reply to `GET /v1/diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResponse {
    pub from: u64,
    pub to: u64,
    /// Sorted by path, byte-wise.
    pub entries: Vec<DiffEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One change, as listed by `GET /v1/log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub rev: u64,
    pub base_rev: u64,
    pub author: String,
    pub message: String,
    /// RFC 3339, in UTC.
    pub time: String,
    /// Every path the change put or deleted, in the order sent.
    pub paths: Vec<String>,
}

/// Reply to `GET /v1/log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogResponse {
    /// The head revision when the log was read.
    pub rev: u64,
    /// Newest first.
    pub entries: Vec<LogEntry>,
    /// Pass as `before` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<u64>,
}

/// Error codes of the read API.
pub mod read_errors {
    pub const INVALID_QUERY: &str = "invalid_query";
    pub const INVALID_PATH: &str = "invalid_path";
    pub const INVALID_CURSOR: &str = "invalid_cursor";
    pub const REV_ABOVE_HEAD: &str = "rev_above_head";
    pub const NOT_FOUND: &str = "not_found";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_paths() {
        for path in [
            "a",
            "src/a.rs",
            "a b/ü/.hidden",
            "...",
            ".shunyax",
            &"x".repeat(255),
        ] {
            assert_eq!(check_path(path), Ok(()), "{path:?}");
        }
        let long = vec!["y".repeat(255); 16].join("/");
        assert_eq!(long.len(), 4095);
        assert_eq!(check_path(&long), Ok(()));
    }

    #[test]
    fn invalid_paths() {
        let too_long = vec!["y".repeat(255); 17].join("/");
        for path in [
            "",
            "/a",
            "a/",
            "a//b",
            ".",
            "a/./b",
            "..",
            "a/../b",
            ".shunya",
            "x/.shunya/y",
            "a\\b",
            "a\nb",
            "a\u{7f}",
            "a\u{85}",
            "\0",
            &"x".repeat(256),
            &too_long,
        ] {
            assert!(check_path(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn ancestors_nearest_first() {
        assert_eq!(ancestors("a/b/c").collect::<Vec<_>>(), ["a/b", "a"]);
        assert_eq!(ancestors("a").count(), 0);
    }

    #[test]
    fn under_matches_the_path_and_below_but_never_a_sibling() {
        assert!(is_under("src", "src"));
        assert!(is_under("src/a", "src"));
        assert!(!is_under("src-old", "src"));
        assert!(!is_under("src-old/a", "src"));
        assert!(!is_under("sr", "src"));
        assert!(is_under("anything", ""));
    }

    #[test]
    fn op_json_shape() {
        let put: Op = serde_json::from_str(r#"{"op": "put", "path": "a", "hash": "h"}"#).unwrap();
        assert_eq!(
            put,
            Op::Put {
                path: "a".into(),
                hash: "h".into()
            }
        );
        let delete: Op = serde_json::from_str(r#"{"op": "delete", "path": "b"}"#).unwrap();
        assert_eq!(delete.path(), "b");
    }

    #[test]
    fn hash_validation() {
        let ok = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert!(is_valid_hash(ok));
        assert!(!is_valid_hash(&ok.to_uppercase()));
        assert!(!is_valid_hash(&ok[1..]));
        assert!(!is_valid_hash(&format!("{}g", &ok[1..])));
        assert!(!is_valid_hash(""));
    }
}
