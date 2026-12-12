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

/// Body of every error reply that has no more specific shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// A stable, machine-readable code, such as `hash_mismatch`.
    pub error: String,
    /// A human-readable explanation.
    pub message: String,
}

/// Error codes of the content store.
pub mod blob_errors {
    pub const INVALID_HASH: &str = "invalid_hash";
    pub const HASH_MISMATCH: &str = "hash_mismatch";
    pub const TOO_LARGE: &str = "too_large";
    pub const TOO_MANY_HASHES: &str = "too_many_hashes";
    pub const NOT_FOUND: &str = "not_found";
}

#[cfg(test)]
mod tests {
    use super::*;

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
