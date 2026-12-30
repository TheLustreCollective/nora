use crate::registry::{head_response, RepoProxyFile, ServedMetadata};
use crate::storage::{Storage, StorageError};
use axum::body::Bytes;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use sha2::Digest;

#[derive(Clone, PartialEq)]
pub(crate) struct Sha256Hex(String);

impl Sha256Hex {
    pub(crate) fn of(body: &[u8]) -> Self {
        Self(hex::encode(sha2::Sha256::digest(body)))
    }

    pub(crate) fn parse(hex: &str) -> Option<Self> {
        (hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then(|| Self(hex.to_string()))
    }
}

impl std::fmt::Display for Sha256Hex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) enum RepoPath<'a> {
    Live(&'a str),
    Pinned(Sha256Hex, &'a str),
}

impl<'a> RepoPath<'a> {
    pub(crate) fn parse(path: &'a str) -> Option<Self> {
        let Some(pinned) = path.strip_prefix("@sha256:") else {
            return Some(Self::Live(path));
        };
        let (hex, rest) = pinned.split_once('/')?;
        let digest = Sha256Hex::parse(hex)?;
        (!rest.is_empty()).then_some(Self::Pinned(digest, rest))
    }
}

pub(crate) trait KeptIndex {
    fn key(&self, digest: &Sha256Hex) -> String;
    fn location(&self, digest: &Sha256Hex) -> String;
}

async fn is_kept(storage: &Storage, index: &impl KeptIndex, digest: &Sha256Hex) -> bool {
    matches!(storage.get(&index.key(digest)).await, Ok(body) if Sha256Hex::of(&body) == *digest)
}

pub(crate) enum Kept {
    New(Sha256Hex),
    Before(Sha256Hex),
    Failed,
}

impl Kept {
    fn digest(&self) -> Option<&Sha256Hex> {
        match self {
            Self::New(digest) | Self::Before(digest) => Some(digest),
            Self::Failed => None,
        }
    }
}

async fn keep_copy(
    storage: &Storage,
    registry: &'static str,
    index: &impl KeptIndex,
    body: &[u8],
) -> Kept {
    let digest = Sha256Hex::of(body);
    // A copy is kept once; one that no longer matches its sha256 is written again, so the pin
    // this answer names serves.
    if is_kept(storage, index, &digest).await {
        return Kept::Before(digest);
    }
    let key = index.key(&digest);
    match storage.put(&key, body).await {
        Ok(()) => Kept::New(digest),
        Err(e) => {
            tracing::error!(registry, key = %key, error = %e, "failed to keep a served index by its sha256");
            Kept::Failed
        }
    }
}

pub(crate) enum LiveIndex {
    Pinned(Bytes, Sha256Hex),
    Unpinned(Bytes),
}

/// The index to answer with: `read` when its copy is kept, else the one that is live under the
/// publish lock, since a rebuild can replace `read` while this waits for the lock.
pub(crate) async fn keep_live<Copies>(
    storage: &Storage,
    rebuild_lock: &tokio::sync::Mutex<()>,
    registry: &'static str,
    index: &impl KeptIndex,
    live_key: &str,
    read: Bytes,
    copies: impl FnOnce(Bytes) -> Copies,
) -> Result<LiveIndex, StorageError>
where
    Copies: std::future::Future<Output = Result<(), String>>,
{
    let digest = Sha256Hex::of(&read);
    if is_kept(storage, index, &digest).await {
        return Ok(LiveIndex::Pinned(read, digest));
    }
    let _guard = rebuild_lock.lock().await;
    let live = storage.get_verified(live_key).await?.accept_open_world();
    if let Err(e) = copies(live.clone()).await {
        tracing::error!(registry, error = %e, "failed to copy the files a kept index names");
        return Ok(LiveIndex::Unpinned(live));
    }
    Ok(match keep_copy(storage, registry, index, &live).await {
        Kept::New(digest) | Kept::Before(digest) => LiveIndex::Pinned(live, digest),
        Kept::Failed => LiveIndex::Unpinned(live),
    })
}

pub(crate) fn name_pin(
    mut response: Response,
    index: &impl KeptIndex,
    digest: &Sha256Hex,
) -> Response {
    if let Ok(location) = header::HeaderValue::try_from(index.location(digest)) {
        response
            .headers_mut()
            .insert(header::CONTENT_LOCATION, location);
    }
    response
}

pub(crate) async fn keep(
    storage: &Storage,
    registry: &'static str,
    index: &impl KeptIndex,
    served: ServedMetadata,
    content_type: &'static str,
) -> (Response, Kept) {
    let kept = keep_copy(storage, registry, index, served.bytes()).await;
    let response = served.response(content_type);
    let response = match kept.digest() {
        Some(digest) => name_pin(response, index, digest),
        None => response,
    };
    (response, kept)
}

pub(crate) async fn read_kept(
    storage: &Storage,
    registry: &'static str,
    index: &impl KeptIndex,
    digest: &Sha256Hex,
) -> Result<Option<Bytes>, Response> {
    let key = index.key(digest);
    let body = match storage.get(&key).await {
        Ok(body) => body,
        Err(StorageError::NotFound) => return Ok(None),
        Err(e) => {
            tracing::error!(registry, error = %e, key = %key, "failed to read a kept index");
            return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    };
    if Sha256Hex::of(&body) != *digest {
        tracing::error!(registry, key = %key, "kept index does not match its sha256");
        return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    Ok(Some(body))
}

pub(crate) async fn read_kept_or_upstream(
    upstream: RepoProxyFile<'_>,
    index: &impl KeptIndex,
    digest: &Sha256Hex,
) -> Result<Bytes, Response> {
    let storage = &upstream.state.storage;
    if let Some(body) = read_kept(storage, upstream.registry, index, digest).await? {
        return Ok(body);
    }
    let file = RepoProxyFile {
        key: index.key(digest),
        ..upstream
    };
    file.store_index(digest).await
}

pub(crate) async fn listed_copy(storage: &Storage, key: &str, sha256: &Sha256Hex) -> Option<Bytes> {
    storage
        .get(key)
        .await
        .ok()
        .filter(|body| Sha256Hex::of(body) == *sha256)
}

pub(crate) async fn store_listed(
    mut file: RepoProxyFile<'_>,
    [first, second]: [String; 2],
    sha256: &Sha256Hex,
) -> Result<Bytes, Response> {
    file.url = first;
    if let Ok(body) = file.store(Some(sha256)).await {
        return Ok(body);
    }
    file.url = second;
    file.store(Some(sha256)).await
}

pub(crate) fn head_index(index: Result<Bytes, Response>, content_type: &'static str) -> Response {
    match index {
        Ok(body) => head_response(Some(body.len() as u64), content_type),
        Err(response) => response,
    }
}

pub(crate) fn immutable_response(content_type: &'static str, body: Bytes) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}
