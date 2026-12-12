//! JSON error replies.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use shunya_api::ErrorResponse;

/// An error reply: a status code and a `{"error": ..., "message": ...}` body.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    /// Boxed to keep `Result<_, ApiError>` small.
    pub body: Box<ErrorResponse>,
}

impl ApiError {
    pub fn new(status: StatusCode, error: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            body: Box::new(ErrorResponse {
                error: error.to_owned(),
                message: message.into(),
                ..ErrorResponse::default()
            }),
        }
    }

    pub fn with_paths(mut self, paths: Vec<String>) -> Self {
        self.body.paths = paths;
        self
    }

    pub fn with_hashes(mut self, hashes: Vec<String>) -> Self {
        self.body.hashes = hashes;
        self
    }

    pub fn bad_request(error: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, error, message)
    }

    /// For failures the client cannot fix. The details go to the log, not the client.
    pub fn internal(context: &str, error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "{context}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal server error",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(*self.body)).into_response()
    }
}
