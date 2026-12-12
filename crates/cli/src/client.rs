//! A blocking client for the Shunya HTTP API.

use std::time::Duration;

use anyhow::{Context, bail};
use reqwest::StatusCode;
use reqwest::blocking::{Client as Http, Response};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use shunya_api::{
    ChangeRequest, DiffEntry, DiffResponse, ErrorResponse, LogResponse, MAX_MISSING_HASHES,
    MissingBlobsRequest, MissingBlobsResponse, RevResponse, TreeEntry, TreeResponse,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Generous: a commit waits for the server's group commit, a blob may be 16 MiB.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Client {
    http: Http,
    base: String,
}

/// What the server said about a change.
pub enum Submitted {
    Committed(u64),
    /// A definite rejection: 409, 400, 422. Nothing was applied.
    Rejected(StatusCode, ErrorResponse),
    /// 503, another server error, or no reply at all: it may or may not have committed.
    Unknown(String),
}

impl Client {
    pub fn new(server: &str) -> anyhow::Result<Self> {
        let http = Http::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("cannot create an HTTP client")?;
        Ok(Self {
            http,
            base: server.trim_end_matches('/').to_owned(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub fn head(&self) -> anyhow::Result<u64> {
        let reply: RevResponse = json(self.http.get(self.url("/v1/head")).send())?;
        Ok(reply.rev)
    }

    /// Every file at or below `path` at `rev`, or `None` if `path` does not exist then.
    pub fn files_below(&self, path: &str, rev: u64) -> anyhow::Result<Option<Vec<TreeEntry>>> {
        let mut files = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut query = vec![
                ("path", path.to_owned()),
                ("rev", rev.to_string()),
                ("recursive", "true".to_owned()),
            ];
            if let Some(cursor) = &cursor {
                query.push(("cursor", cursor.clone()));
            }
            let response = self
                .http
                .get(self.url("/v1/tree"))
                .query(&query)
                .send()
                .with_context(|| format!("cannot reach the server at {}", self.base))?;
            if response.status() == StatusCode::NOT_FOUND && cursor.is_none() {
                return Ok(None);
            }
            let page: TreeResponse = json(Ok(response))?;
            files.extend(
                page.entries
                    .into_iter()
                    .filter(|e| e.kind == shunya_api::Kind::File),
            );
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(Some(files)),
            }
        }
    }

    /// The bytes of a blob, checked against its hash.
    pub fn download(&self, hash: &str) -> anyhow::Result<Vec<u8>> {
        let response = self
            .http
            .get(self.url(&format!("/v1/blobs/{hash}")))
            .send()
            .with_context(|| format!("cannot reach the server at {}", self.base))?;
        let response = ok(response)?;
        let bytes = response.bytes().context("cannot download a file")?.to_vec();
        if hex::encode(Sha256::digest(&bytes)) != hash {
            bail!("the server sent a file that does not match its hash {hash}");
        }
        Ok(bytes)
    }

    pub fn upload(&self, hash: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
        let response = self
            .http
            .put(self.url(&format!("/v1/blobs/{hash}")))
            .body(bytes)
            .send()
            .with_context(|| format!("cannot reach the server at {}", self.base))?;
        ok(response)?;
        Ok(())
    }

    /// The hashes the server does not have.
    pub fn missing(&self, hashes: &[String]) -> anyhow::Result<Vec<String>> {
        let mut missing = Vec::new();
        for chunk in hashes.chunks(MAX_MISSING_HASHES) {
            let reply: MissingBlobsResponse = json(
                self.http
                    .post(self.url("/v1/blobs/missing"))
                    .json(&MissingBlobsRequest {
                        hashes: chunk.to_vec(),
                    })
                    .send(),
            )?;
            missing.extend(reply.missing);
        }
        Ok(missing)
    }

    pub fn submit(&self, request: &ChangeRequest) -> Submitted {
        let response = match self.http.post(self.url("/v1/changes")).json(request).send() {
            Ok(response) => response,
            Err(error) => return Submitted::Unknown(format!("no reply from the server: {error}")),
        };
        let status = response.status();
        if status == StatusCode::OK {
            return match response.json::<RevResponse>() {
                Ok(reply) => Submitted::Committed(reply.rev),
                Err(error) => Submitted::Unknown(format!("unreadable reply: {error}")),
            };
        }
        let body: Option<ErrorResponse> = response.json().ok();
        if status.is_client_error() {
            let body = body.unwrap_or_else(|| ErrorResponse {
                error: status.to_string(),
                ..ErrorResponse::default()
            });
            Submitted::Rejected(status, body)
        } else {
            let detail = body.map(|b| b.error).unwrap_or_else(|| status.to_string());
            Submitted::Unknown(format!("the server replied {detail}"))
        }
    }

    /// Every file below any of `prefixes` that changed in `(from, to]`.
    pub fn diff(&self, from: u64, to: u64, prefixes: &[String]) -> anyhow::Result<Vec<DiffEntry>> {
        let mut entries = Vec::new();
        // No prefix is the whole repository. The server takes at most 1000 per request.
        let chunks: Vec<&[String]> = if prefixes.is_empty() {
            vec![&[]]
        } else {
            prefixes.chunks(500).collect()
        };
        for chunk in chunks {
            let mut cursor: Option<String> = None;
            loop {
                let mut query = vec![("from", from.to_string()), ("to", to.to_string())];
                query.extend(chunk.iter().map(|p| ("prefix", p.clone())));
                if let Some(cursor) = &cursor {
                    query.push(("cursor", cursor.clone()));
                }
                let page: DiffResponse =
                    json(self.http.get(self.url("/v1/diff")).query(&query).send())?;
                entries.extend(page.entries);
                match page.next_cursor {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries.dedup_by(|a, b| a.path == b.path);
        Ok(entries)
    }

    pub fn log(&self, path: &str, limit: u64) -> anyhow::Result<LogResponse> {
        let mut query = vec![("limit", limit.to_string())];
        if !path.is_empty() {
            query.push(("path", path.to_owned()));
        }
        json(self.http.get(self.url("/v1/log")).query(&query).send())
    }
}

fn ok(response: Response) -> anyhow::Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let detail = match response.json::<ErrorResponse>() {
        Ok(body) if !body.message.is_empty() => format!("{}: {}", body.error, body.message),
        Ok(body) => body.error,
        Err(_) => String::new(),
    };
    bail!("the server replied {status} {detail}")
}

fn json<T: DeserializeOwned>(sent: reqwest::Result<Response>) -> anyhow::Result<T> {
    let response = sent.context("cannot reach the server")?;
    ok(response)?
        .json()
        .context("cannot read the server's reply")
}
