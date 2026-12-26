use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    future::Future,
};

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use futures::{StreamExt, TryStreamExt};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{
    activity_log::{ActionType, ActivityEntry},
    audit::AuditEntry,
    auth::{audit_actor, enforce_namespace_scope, AuthenticatedUser, NamespaceAuthority},
    cache_ttl,
    config::{
        registry::{repo_upstream, RepoProxyEntry},
        Config,
    },
    datetime::now_unix,
    registry::{keys_as_read, proxied_repo_conflict, read_json_sidecars, SIDECAR_READ_CONCURRENCY},
    registry_type::RegistryType,
    signing::RepoSigner,
    storage::{FileMeta, Storage, StorageError},
    validation::validate_storage_key,
    AppState,
};

pub(crate) const PREFIX: &str = ".nora-txn/";

const HEADER: &str = "x-nora-transaction";

const COPY_SOURCE: &str = "x-nora-copy-source";

const OPEN_SECS: i64 = 24 * 60 * 60;

const REMEMBERED_SECS: i64 = 30 * 24 * 60 * 60;

pub(crate) trait PackageRecord:
    Serialize + DeserializeOwned + Send + Sync + 'static
{
    fn path(&self) -> &str;

    fn sha256(&self) -> &str;

    fn copied_at(self, now: u64) -> Self;
}

pub(crate) trait HostedRegistry: Send + Sync + 'static {
    const REGISTRY: RegistryType;

    type Record: PackageRecord;

    fn enabled(config: &Config) -> bool;

    fn proxies(config: &Config) -> &BTreeMap<String, RepoProxyEntry>;

    fn package_key(repo: &str, path: &str) -> String;

    fn sidecar_prefix(repo: &str) -> String;

    fn sidecar_key(repo: &str, path: &str) -> String;

    fn publish_lock_key(repo: &str) -> String;

    fn rebuild_index(
        storage: &Storage,
        signer: Option<&RepoSigner>,
        repo: &str,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

pub(super) fn routes<R: HostedRegistry>() -> Router<AppState> {
    let operations = format!("/{}/{{repo}}/-", R::REGISTRY.as_str());

    let transaction = format!("{operations}/transactions/{{id}}");

    Router::new()
        .route(&format!("{operations}/copy"), post(copy_repository::<R>))
        .route(&transaction, post(open::<R>).delete(abort::<R>))
        .route(&format!("{transaction}/commit"), post(commit::<R>))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TransactionId(String);

impl TransactionId {
    fn parse(id: &str) -> Option<Self> {
        let legal = (1..=64).contains(&id.len())
            && !id.starts_with('.')
            && !id.contains("..")
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));

        legal.then(|| Self(id.to_string()))
    }

    pub(super) fn from_headers(headers: &HeaderMap) -> Result<Option<Self>, Refusal> {
        headers
            .get(HEADER)
            .map(|value| {
                value
                    .to_str()
                    .ok()
                    .and_then(Self::parse)
                    .ok_or(Refusal::InvalidId)
            })
            .transpose()
    }
}

pub(super) enum Refusal {
    Disabled,
    Proxied,
    InvalidId,
    InvalidRepository,
    InvalidSource,
    OutOfScope,
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Disabled => StatusCode::NOT_FOUND.into_response(),
            Self::Proxied => CodedRefusal::Proxied.into_response(),
            Self::InvalidId => (StatusCode::BAD_REQUEST, "Invalid transaction id").into_response(),
            Self::InvalidRepository => {
                (StatusCode::BAD_REQUEST, "Invalid repository name").into_response()
            }
            Self::InvalidSource => (
                StatusCode::BAD_REQUEST,
                "X-Nora-Copy-Source must name another repository",
            )
                .into_response(),
            Self::OutOfScope => StatusCode::FORBIDDEN.into_response(),
        }
    }
}

enum CodedRefusal {
    NotOpen,
    NoSuchRepository,
    SourceChanged,
    PublishedWithOtherBytes,
    PackagePublished,
    OpenForUploads,
    OpenForCopy,
    CopyOfAnotherSource,
    Proxied,
    AbortOfCommitted,
    Committed,
    Expired,
}

impl CodedRefusal {
    fn parts(self) -> (StatusCode, &'static str, &'static str) {
        match self {
            Self::NotOpen => (StatusCode::NOT_FOUND, "not_open", "Transaction is not open"),
            Self::NoSuchRepository => (
                StatusCode::NOT_FOUND,
                "no_such_repository",
                "No such repository",
            ),
            Self::SourceChanged => (
                StatusCode::CONFLICT,
                "source_changed",
                "The source repository changed during the copy. Repeat the call to read it again",
            ),
            Self::PublishedWithOtherBytes => (
                StatusCode::CONFLICT,
                "published_with_other_bytes",
                "A package is already published with other bytes",
            ),
            Self::PackagePublished => (
                StatusCode::CONFLICT,
                "package_published",
                "Package is already published",
            ),
            Self::OpenForUploads => (
                StatusCode::CONFLICT,
                "open_for_uploads",
                "Transaction is open for uploads",
            ),
            Self::OpenForCopy => (
                StatusCode::CONFLICT,
                "open_for_copy",
                "Transaction is open for a copy of a repository",
            ),
            Self::CopyOfAnotherSource => (
                StatusCode::CONFLICT,
                "copy_of_another_source",
                "Transaction is a copy of another repository",
            ),
            Self::Proxied => (
                StatusCode::CONFLICT,
                "proxied",
                "Repository is a pull-through proxy (read-only)",
            ),
            Self::AbortOfCommitted => (
                StatusCode::CONFLICT,
                "committed",
                "Transaction is committed",
            ),
            Self::Committed => (StatusCode::GONE, "committed", "Transaction is committed"),
            Self::Expired => (StatusCode::GONE, "expired", "Transaction is expired"),
        }
    }
}

impl IntoResponse for CodedRefusal {
    fn into_response(self) -> Response {
        let (status, error, message) = self.parts();

        (
            status,
            Json(serde_json::json!({ "error": error, "message": message })),
        )
            .into_response()
    }
}

enum Failure {
    Refused(CodedRefusal),
    Storage(String),
}

impl From<CodedRefusal> for Failure {
    fn from(refusal: CodedRefusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self::Storage(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Copied {
    source: String,
    present: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Outcome {
    packages: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    copied: Option<Copied>,
}

impl IntoResponse for Outcome {
    fn into_response(self) -> Response {
        let packages = self.packages;

        Json(match self.copied {
            None => serde_json::json!({ "packages": packages }),
            Some(Copied { present, .. }) => {
                serde_json::json!({ "packages": packages, "present": present })
            }
        })
        .into_response()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Purpose {
    Uploads,
    CopyOf(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum TransactionState {
    Open {
        purpose: Purpose,
    },
    Committed {
        at: i64,
        #[serde(flatten)]
        outcome: Outcome,
    },
    Published {
        at: i64,
        #[serde(flatten)]
        outcome: Outcome,
    },
    Expired {
        at: i64,
    },
}

impl TransactionState {
    const DECISIVE_FIRST: [&'static str; 4] = ["expired", "published", "committed", "open"];

    fn name(&self) -> &'static str {
        match self {
            Self::Open { .. } => "open",
            Self::Committed { .. } => "committed",
            Self::Published { .. } => "published",
            Self::Expired { .. } => "expired",
        }
    }
}

pub(super) struct StagedPackage<'a> {
    pub path: &'a str,
    pub name: &'a str,
    pub body: &'a [u8],
    pub sidecar: &'a [u8],
}

struct Transaction<'a> {
    storage: &'a Storage,
    root: String,
}

fn registry_root(registry: RegistryType) -> String {
    format!("{PREFIX}{}/", registry.as_str())
}

fn repo_root<R: HostedRegistry>(repo: &str) -> String {
    format!("{}{repo}/", registry_root(R::REGISTRY))
}

fn transaction_file<'a>(root: &str, key: &'a str) -> Option<(&'a str, &'a str, &'a str)> {
    let (repo, rest) = key.strip_prefix(root)?.split_once('/')?;

    let (id, file) = rest.split_once('/')?;

    Some((repo, id, file))
}

async fn internal_keys(storage: &Storage, prefix: &str) -> Result<Vec<String>, String> {
    storage
        .list_internal_as_read(prefix)
        .await
        .map_err(|e| format!("list {prefix}: {}", e.operator_detail()))
}

async fn put(storage: &Storage, key: &str, data: &[u8]) -> Result<(), String> {
    storage
        .put(key, data)
        .await
        .map_err(|e| format!("write {key}: {e}"))
}

async fn delete(storage: &Storage, key: &str) -> Result<(), String> {
    match storage.delete(key).await {
        Ok(()) | Err(StorageError::NotFound) => Ok(()),
        Err(e) => Err(format!("delete {key}: {e}")),
    }
}

async fn copy(storage: &Storage, from: &str, to: &str) -> Result<(), String> {
    storage
        .copy(from, to, None)
        .await
        .map_err(|e| format!("copy {from} to {to}: {e}"))
}

async fn live_keys<R: HostedRegistry>(
    storage: &Storage,
    repo: &str,
) -> Result<HashSet<String>, String> {
    let prefix = R::package_key(repo, "");

    let keys = keys_as_read(storage, &prefix)
        .await
        .map_err(|e| format!("list {prefix}: {}", e.operator_detail()))?;

    Ok(keys.into_iter().collect())
}

async fn source_records<R: HostedRegistry>(
    storage: &Storage,
    source: &str,
) -> Result<Vec<R::Record>, Failure> {
    let prefix = R::sidecar_prefix(source);

    let keys = keys_as_read(storage, &prefix)
        .await
        .map_err(|e| format!("list {prefix}: {}", e.operator_detail()))?;

    futures::stream::iter(keys.into_iter().filter(|key| key.ends_with(".json")))
        .map(|key| async move {
            match storage.get(&key).await {
                Ok(data) => serde_json::from_slice(&data)
                    .map_err(|e| Failure::Storage(format!("parse {key}: {e}"))),
                Err(StorageError::NotFound) => Err(CodedRefusal::SourceChanged.into()),
                Err(e) => Err(Failure::Storage(format!("read {key}: {e}"))),
            }
        })
        .buffer_unordered(SIDECAR_READ_CONCURRENCY)
        .try_collect()
        .await
}

impl<'a> Transaction<'a> {
    fn new<R: HostedRegistry>(storage: &'a Storage, repo: &str, id: &str) -> Self {
        Self {
            storage,
            root: format!("{}{id}/", repo_root::<R>(repo)),
        }
    }

    fn marker_key(&self, state: &str) -> String {
        format!("{}{state}.json", self.root)
    }

    fn package_key(&self, path: &str) -> String {
        format!("{}packages/{path}", self.root)
    }

    fn sidecar_prefix(&self) -> String {
        format!("{}sidecars/", self.root)
    }

    fn sidecar_key(&self, path: &str) -> String {
        format!("{}{path}.json", self.sidecar_prefix())
    }

    async fn state(&self) -> Result<Option<TransactionState>, String> {
        for state in TransactionState::DECISIVE_FIRST {
            let key = self.marker_key(state);

            match self.storage.get(&key).await {
                Ok(data) => {
                    return serde_json::from_slice(&data)
                        .map(Some)
                        .map_err(|e| format!("parse {key}: {e}"));
                }
                Err(StorageError::NotFound) => {}
                Err(e) => return Err(format!("read {key}: {e}")),
            }
        }

        Ok(None)
    }

    async fn mark(&self, state: TransactionState) -> Result<(), String> {
        let json = serde_json::to_vec(&state).map_err(|e| format!("serialize state: {e}"))?;

        put(self.storage, &self.marker_key(state.name()), &json).await
    }

    async fn open(&self) -> Result<Response, Failure> {
        match self.state().await? {
            None
            | Some(TransactionState::Open {
                purpose: Purpose::Uploads,
            }) => {
                self.mark(TransactionState::Open {
                    purpose: Purpose::Uploads,
                })
                .await?;

                Ok(StatusCode::OK.into_response())
            }
            Some(TransactionState::Open {
                purpose: Purpose::CopyOf(_),
            }) => Err(CodedRefusal::OpenForCopy.into()),
            Some(TransactionState::Committed { .. } | TransactionState::Published { .. }) => {
                Ok(StatusCode::OK.into_response())
            }
            Some(TransactionState::Expired { .. }) => Err(CodedRefusal::Expired.into()),
        }
    }

    async fn stage<R: HostedRegistry>(
        &self,
        repo: &str,
        package: &StagedPackage<'_>,
    ) -> Result<Response, Failure> {
        match self.state().await? {
            None => return Err(CodedRefusal::NotOpen.into()),
            Some(TransactionState::Open {
                purpose: Purpose::Uploads,
            }) => {}
            Some(TransactionState::Open {
                purpose: Purpose::CopyOf(_),
            }) => return Err(CodedRefusal::OpenForCopy.into()),
            Some(TransactionState::Committed { .. } | TransactionState::Published { .. }) => {
                return Err(CodedRefusal::Committed.into());
            }
            Some(TransactionState::Expired { .. }) => return Err(CodedRefusal::Expired.into()),
        }

        let live = R::package_key(repo, package.path);

        if self.storage.stat(&live).await.is_some() {
            return Err(CodedRefusal::PackagePublished.into());
        }

        self.put_sidecar_then_package(package).await?;

        self.mark(TransactionState::Open {
            purpose: Purpose::Uploads,
        })
        .await?;

        Ok(StatusCode::CREATED.into_response())
    }

    async fn put_sidecar_then_package(&self, package: &StagedPackage<'_>) -> Result<(), String> {
        put(
            self.storage,
            &self.sidecar_key(package.path),
            package.sidecar,
        )
        .await?;

        put(self.storage, &self.package_key(package.path), package.body).await
    }

    async fn staged_packages(&self) -> Result<usize, String> {
        let packages = self.package_key("");

        Ok(internal_keys(self.storage, &self.root)
            .await?
            .iter()
            .filter(|key| key.starts_with(&packages))
            .count())
    }

    async fn commit<R: HostedRegistry>(
        &self,
        state: &AppState,
        repo: &str,
        audit: AuditEntry,
    ) -> Result<Response, Failure> {
        match self.state().await? {
            None => Err(CodedRefusal::NotOpen.into()),
            Some(TransactionState::Expired { .. }) => Err(CodedRefusal::Expired.into()),
            Some(TransactionState::Published { outcome, .. }) => Ok(outcome.into_response()),
            Some(TransactionState::Committed { outcome, .. }) => {
                self.publish::<R>(state, repo, &outcome).await?;

                Ok(outcome.into_response())
            }
            Some(TransactionState::Open {
                purpose: Purpose::CopyOf(_),
            }) => Err(CodedRefusal::OpenForCopy.into()),
            Some(TransactionState::Open {
                purpose: Purpose::Uploads,
            }) => {
                let outcome = Outcome {
                    packages: self.staged_packages().await?,
                    copied: None,
                };

                Ok(self.commit_open::<R>(state, repo, outcome, audit).await?)
            }
        }
    }

    async fn commit_open<R: HostedRegistry>(
        &self,
        state: &AppState,
        repo: &str,
        outcome: Outcome,
        audit: AuditEntry,
    ) -> Result<Response, String> {
        self.mark(TransactionState::Committed {
            at: now_unix(),
            outcome: outcome.clone(),
        })
        .await?;

        state.activity.push(ActivityEntry::new(
            ActionType::Push,
            audit.artifact.clone(),
            R::REGISTRY,
            "LOCAL",
        ));

        state.audit.log(audit);

        self.publish::<R>(state, repo, &outcome).await?;

        Ok(outcome.into_response())
    }

    async fn copy_repository<R: HostedRegistry>(
        &self,
        state: &AppState,
        repo: &str,
        source: &str,
        audit: AuditEntry,
    ) -> Result<Response, Failure> {
        match self.state().await? {
            None => {}
            Some(TransactionState::Open {
                purpose: Purpose::CopyOf(open),
            }) if open == source => {}
            Some(TransactionState::Open {
                purpose: Purpose::CopyOf(_),
            }) => return Err(CodedRefusal::CopyOfAnotherSource.into()),
            Some(TransactionState::Open {
                purpose: Purpose::Uploads,
            }) => return Err(CodedRefusal::OpenForUploads.into()),
            Some(TransactionState::Expired { .. }) => return Err(CodedRefusal::Expired.into()),
            Some(
                TransactionState::Committed { outcome, .. }
                | TransactionState::Published { outcome, .. },
            ) => {
                return match outcome.copied {
                    None => Err(CodedRefusal::Committed.into()),
                    Some(copied) if copied.source != source => {
                        Err(CodedRefusal::CopyOfAnotherSource.into())
                    }
                    Some(_) => self.commit::<R>(state, repo, audit).await,
                };
            }
        }

        if !stopped_commits::<R>(self.storage, source).await?.is_empty() {
            R::rebuild_index(self.storage, state.signer.as_deref(), source).await?;

            state.repo_index.invalidate(R::REGISTRY.as_str());
        }

        let records = source_records::<R>(self.storage, source).await?;

        if records.is_empty() {
            return Err(CodedRefusal::NoSuchRepository.into());
        }

        complete_committed::<R>(self.storage, repo).await?;

        let live = live_keys::<R>(self.storage, repo).await?;

        let published: Vec<R::Record> =
            read_json_sidecars(self.storage, &R::sidecar_prefix(repo)).await?;

        let published: BTreeMap<&str, &str> = published
            .iter()
            .map(|record| (record.path(), record.sha256()))
            .collect();

        let (present, missing): (Vec<_>, Vec<_>) = records
            .into_iter()
            .partition(|record| live.contains(&R::package_key(repo, record.path())));

        if present
            .iter()
            .any(|record| published.get(record.path()) != Some(&record.sha256()))
        {
            self.abort().await?;

            return Err(CodedRefusal::PublishedWithOtherBytes.into());
        }

        self.mark(TransactionState::Open {
            purpose: Purpose::CopyOf(source.to_string()),
        })
        .await?;

        let listed = missing
            .iter()
            .flat_map(|record| {
                [
                    self.sidecar_key(record.path()),
                    self.package_key(record.path()),
                ]
            })
            .collect();

        self.clear_except(&listed).await?;

        let packages = missing.len();

        let now = cache_ttl::now_unix();

        futures::stream::iter(missing)
            .map(|record| self.stage_copy::<R>(source, record, now))
            .buffer_unordered(SIDECAR_READ_CONCURRENCY)
            .try_collect::<()>()
            .await?;

        let audit = AuditEntry {
            detail: format!("{source}: {packages} copied, {} present", present.len()),
            ..audit
        };

        let outcome = Outcome {
            packages,
            copied: Some(Copied {
                source: source.to_string(),
                present: present.len(),
            }),
        };

        Ok(self.commit_open::<R>(state, repo, outcome, audit).await?)
    }

    async fn stage_copy<R: HostedRegistry>(
        &self,
        source: &str,
        record: R::Record,
        now: u64,
    ) -> Result<(), Failure> {
        let path = record.path().to_string();

        let sha256 = record.sha256().to_string();

        if !self.holds_record::<R>(&path, &sha256).await {
            let sidecar = serde_json::to_vec(&record.copied_at(now))
                .map_err(|e| format!("serialize record of {path}: {e}"))?;

            put(self.storage, &self.sidecar_key(&path), &sidecar).await?;
        }

        let staged = self.package_key(&path);

        if self.storage.pin(&staged).await.as_ref() == Some(&sha256) {
            return Ok(());
        }

        let package = R::package_key(source, &path);

        match self.storage.copy(&package, &staged, None).await {
            Ok(()) => {}
            Err(StorageError::NotFound) => return Err(CodedRefusal::SourceChanged.into()),
            Err(e) => return Err(format!("copy {package} to {staged}: {e}").into()),
        }

        match self.storage.pin(&staged).await {
            Some(copied) if copied != sha256 => Err(CodedRefusal::SourceChanged.into()),
            Some(_) | None => Ok(()),
        }
    }

    async fn holds_record<R: HostedRegistry>(&self, path: &str, sha256: &str) -> bool {
        match self.storage.get(&self.sidecar_key(path)).await {
            Ok(sidecar) => serde_json::from_slice::<R::Record>(&sidecar)
                .is_ok_and(|record| record.sha256() == sha256),
            Err(_) => false,
        }
    }

    async fn publish<R: HostedRegistry>(
        &self,
        state: &AppState,
        repo: &str,
        outcome: &Outcome,
    ) -> Result<(), String> {
        R::rebuild_index(self.storage, state.signer.as_deref(), repo).await?;

        state.repo_index.invalidate(R::REGISTRY.as_str());

        self.mark(TransactionState::Published {
            at: now_unix(),
            outcome: outcome.clone(),
        })
        .await
    }

    async fn move_to_repository<R: HostedRegistry>(
        &self,
        repo: &str,
        paths: Vec<String>,
    ) -> Result<(), String> {
        let live = live_keys::<R>(self.storage, repo).await?;

        futures::stream::iter(paths)
            .map(|path| {
                let live = &live;

                async move { self.move_package::<R>(repo, &path, live).await }
            })
            .buffer_unordered(SIDECAR_READ_CONCURRENCY)
            .try_collect()
            .await
    }

    async fn move_package<R: HostedRegistry>(
        &self,
        repo: &str,
        path: &str,
        live: &HashSet<String>,
    ) -> Result<(), String> {
        if !live.contains(&R::package_key(repo, path)) {
            self.copy_sidecar_then_package::<R>(repo, path).await?;
        }

        delete(self.storage, &self.package_key(path)).await?;

        delete(self.storage, &self.sidecar_key(path)).await
    }

    async fn copy_sidecar_then_package<R: HostedRegistry>(
        &self,
        repo: &str,
        path: &str,
    ) -> Result<(), String> {
        copy(
            self.storage,
            &self.sidecar_key(path),
            &R::sidecar_key(repo, path),
        )
        .await?;

        copy(
            self.storage,
            &self.package_key(path),
            &R::package_key(repo, path),
        )
        .await
    }

    async fn clear(&self) -> Result<(), String> {
        self.clear_except(&HashSet::new()).await
    }

    async fn clear_except(&self, kept: &HashSet<String>) -> Result<(), String> {
        for key in internal_keys(self.storage, &self.root).await? {
            let staged =
                key.starts_with(&self.package_key("")) || key.starts_with(&self.sidecar_prefix());

            if staged && !kept.contains(&key) {
                delete(self.storage, &key).await?;
            }
        }

        Ok(())
    }

    async fn expire(&self, now: i64) -> Result<(), String> {
        self.mark(TransactionState::Expired { at: now }).await?;

        self.clear().await
    }

    async fn forget(&self) -> Result<(), String> {
        self.clear().await?;

        for state in TransactionState::DECISIVE_FIRST.iter().rev() {
            delete(self.storage, &self.marker_key(state)).await?;
        }

        Ok(())
    }

    async fn open_until(&self) -> Option<i64> {
        let opened = self.storage.stat(&self.marker_key("open")).await?;

        Some(i64::try_from(opened.modified).ok()? + OPEN_SECS)
    }

    async fn abort(&self) -> Result<Response, Failure> {
        match self.state().await? {
            None => {}
            Some(TransactionState::Committed { .. } | TransactionState::Published { .. }) => {
                return Err(CodedRefusal::AbortOfCommitted.into());
            }
            Some(TransactionState::Open { .. }) => {
                self.expire(now_unix()).await?;

                self.forget().await?;
            }
            Some(TransactionState::Expired { .. }) => self.forget().await?,
        }

        Ok(StatusCode::NO_CONTENT.into_response())
    }

    async fn maintain<R: HostedRegistry>(
        &self,
        state: &AppState,
        repo: &str,
        now: i64,
    ) -> Result<(), String> {
        match self.state().await? {
            Some(TransactionState::Open { .. }) => match self.open_until().await {
                Some(until) if until <= now => self.expire(now).await,
                Some(_) | None => Ok(()),
            },
            Some(TransactionState::Committed { outcome, .. }) => {
                self.publish::<R>(state, repo, &outcome).await
            }
            Some(TransactionState::Published { at, .. } | TransactionState::Expired { at })
                if now - at >= REMEMBERED_SECS =>
            {
                self.forget().await
            }
            Some(TransactionState::Expired { .. }) => self.clear().await,
            Some(TransactionState::Published { .. }) | None => Ok(()),
        }
    }
}

async fn stopped_commits<'a, R: HostedRegistry>(
    storage: &'a Storage,
    repo: &str,
) -> Result<Vec<(Transaction<'a>, Vec<String>)>, String> {
    let root = repo_root::<R>(repo);

    let keys = internal_keys(storage, &root).await?;

    let mut staged: BTreeMap<&str, Vec<String>> = BTreeMap::new();

    for (id, file) in keys
        .iter()
        .filter_map(|key| key.strip_prefix(&root)?.split_once('/'))
    {
        if let Some(path) = file.strip_prefix("packages/") {
            staged.entry(id).or_default().push(path.to_string());
        }
    }

    let mut committed = BTreeMap::new();

    for (id, paths) in staged {
        let transaction = Transaction::new::<R>(storage, repo, id);

        if let Some(TransactionState::Committed { at, .. }) = transaction.state().await? {
            committed.insert((at, id), (transaction, paths));
        }
    }

    Ok(committed.into_values().collect())
}

pub(crate) async fn complete_committed<R: HostedRegistry>(
    storage: &Storage,
    repo: &str,
) -> Result<(), String> {
    for (transaction, paths) in stopped_commits::<R>(storage, repo).await? {
        transaction.move_to_repository::<R>(repo, paths).await?;
    }

    Ok(())
}

pub(super) async fn staged_package<R: HostedRegistry>(
    storage: &Storage,
    repo: &str,
    id: &TransactionId,
    path: &str,
) -> Option<FileMeta> {
    let transaction = Transaction::new::<R>(storage, repo, &id.0);

    storage.stat(&transaction.package_key(path)).await
}

pub(super) fn proxied_upload(headers: &HeaderMap) -> Response {
    if headers.contains_key(HEADER) {
        Refusal::Proxied.into_response()
    } else {
        proxied_repo_conflict()
    }
}

pub(super) async fn stage<R: HostedRegistry>(
    state: &AppState,
    repo: &str,
    id: &TransactionId,
    package: StagedPackage<'_>,
    actor: &str,
) -> Response {
    let transaction = Transaction::new::<R>(&state.storage, repo, &id.0);

    if validate_storage_key(&transaction.sidecar_key(package.path)).is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let lock = state.publish_lock(&R::publish_lock_key(repo));

    let _guard = lock.lock().await;

    let response = answer::<R>(repo, transaction.stage::<R>(repo, &package).await);

    if response.status() == StatusCode::CREATED {
        let registry = R::REGISTRY.as_str();

        state.metrics.record_upload(registry);

        state.audit.log(AuditEntry::new(
            "stage",
            actor,
            package.name,
            registry,
            &id.0,
        ));
    }

    response
}

fn answer<R: HostedRegistry>(repo: &str, result: Result<Response, Failure>) -> Response {
    match result {
        Ok(response) => response,
        Err(Failure::Refused(refusal)) => refusal.into_response(),
        Err(Failure::Storage(error)) => {
            tracing::error!(registry = R::REGISTRY.as_str(), repo = %repo, error = %error, "package transaction failed");

            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn legal_repository<R: HostedRegistry>(repo: &str) -> bool {
    !repo.contains('/')
        && !repo.starts_with('.')
        && validate_storage_key(&R::publish_lock_key(repo)).is_ok()
}

fn requested<'a, R: HostedRegistry>(
    state: &'a AppState,
    authority: &NamespaceAuthority,
    repo: &str,
    id: &str,
) -> Result<Transaction<'a>, Refusal> {
    if !R::enabled(&state.config) {
        return Err(Refusal::Disabled);
    }

    if repo_upstream(R::proxies(&state.config), repo).is_some() {
        return Err(Refusal::Proxied);
    }

    let id = TransactionId::parse(id).ok_or(Refusal::InvalidId)?;

    let transaction = Transaction::new::<R>(&state.storage, repo, &id.0);

    if !legal_repository::<R>(repo)
        || validate_storage_key(&transaction.marker_key("committed")).is_err()
    {
        return Err(Refusal::InvalidRepository);
    }

    if enforce_namespace_scope(authority, repo).is_err() {
        return Err(Refusal::OutOfScope);
    }

    Ok(transaction)
}

async fn open<R: HostedRegistry>(
    State(state): State<AppState>,
    Path((repo, id)): Path<(String, String)>,
    Extension(authority): Extension<NamespaceAuthority>,
) -> Result<Response, Refusal> {
    let transaction = requested::<R>(&state, &authority, &repo, &id)?;

    let lock = state.publish_lock(&R::publish_lock_key(&repo));

    let _guard = lock.lock().await;

    Ok(answer::<R>(&repo, transaction.open().await))
}

async fn commit<R: HostedRegistry>(
    State(state): State<AppState>,
    Path((repo, id)): Path<(String, String)>,
    Extension(authority): Extension<NamespaceAuthority>,
    user: Option<Extension<AuthenticatedUser>>,
) -> Result<Response, Refusal> {
    let transaction = requested::<R>(&state, &authority, &repo, &id)?;

    let audit = AuditEntry::new(
        "commit",
        audit_actor(&user),
        &format!("{repo}/{id}"),
        R::REGISTRY.as_str(),
        "",
    );

    let lock = state.publish_lock(&R::publish_lock_key(&repo));

    let _guard = lock.lock().await;

    let committed = transaction.commit::<R>(&state, &repo, audit).await;

    Ok(answer::<R>(&repo, committed))
}

async fn copy_repository<R: HostedRegistry>(
    State(state): State<AppState>,
    Path(repo): Path<String>,
    Extension(authority): Extension<NamespaceAuthority>,
    user: Option<Extension<AuthenticatedUser>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let id = TransactionId::from_headers(&headers)?.ok_or(Refusal::InvalidId)?;

    let transaction = requested::<R>(&state, &authority, &repo, &id.0)?;

    let source = copy_source::<R>(&state.config, &headers, &repo)?;

    let audit = AuditEntry::new(
        "copy",
        audit_actor(&user),
        &format!("{repo}/{}", id.0),
        R::REGISTRY.as_str(),
        source,
    );

    let mut lock_order = [source, &repo].map(R::publish_lock_key);

    lock_order.sort();

    let [first, second] = lock_order.map(|key| state.publish_lock(&key));

    let _first_guard = first.lock().await;

    let _second_guard = second.lock().await;

    let copied = transaction
        .copy_repository::<R>(&state, &repo, source, audit)
        .await;

    Ok(answer::<R>(&repo, copied))
}

fn copy_source<'a, R: HostedRegistry>(
    config: &Config,
    headers: &'a HeaderMap,
    repo: &str,
) -> Result<&'a str, Refusal> {
    let source = headers
        .get(COPY_SOURCE)
        .and_then(|source| source.to_str().ok())
        .filter(|source| *source != repo && legal_repository::<R>(source))
        .ok_or(Refusal::InvalidSource)?;

    if repo_upstream(R::proxies(config), source).is_some() {
        return Err(Refusal::Proxied);
    }

    Ok(source)
}

async fn abort<R: HostedRegistry>(
    State(state): State<AppState>,
    Path((repo, id)): Path<(String, String)>,
    Extension(authority): Extension<NamespaceAuthority>,
    user: Option<Extension<AuthenticatedUser>>,
) -> Result<Response, Refusal> {
    let transaction = requested::<R>(&state, &authority, &repo, &id)?;

    let lock = state.publish_lock(&R::publish_lock_key(&repo));

    let _guard = lock.lock().await;

    let response = answer::<R>(&repo, transaction.abort().await);

    if response.status() == StatusCode::NO_CONTENT {
        state.audit.log(AuditEntry::new(
            "abort",
            audit_actor(&user),
            &format!("{repo}/{id}"),
            R::REGISTRY.as_str(),
            "",
        ));
    }

    Ok(response)
}

pub(super) async fn repos_with_unfinished_transactions(
    storage: &Storage,
    registry: RegistryType,
) -> Result<BTreeSet<String>, StorageError> {
    let root = registry_root(registry);

    let keys = storage.list_internal_as_read(&root).await?;

    let mut transactions: BTreeMap<(&str, &str), HashSet<&str>> = BTreeMap::new();

    for (repo, id, file) in keys.iter().filter_map(|key| transaction_file(&root, key)) {
        transactions.entry((repo, id)).or_default().insert(file);
    }

    Ok(transactions
        .into_iter()
        .filter(|(_, files)| is_unfinished(files))
        .map(|((repo, _), _)| repo.to_string())
        .collect())
}

fn is_unfinished(files: &HashSet<&str>) -> bool {
    let decisive = TransactionState::DECISIVE_FIRST
        .into_iter()
        .find(|state| files.contains(format!("{state}.json").as_str()));

    matches!(decisive, Some("committed" | "open"))
}

pub(crate) async fn maintain(state: &AppState, now: i64) {
    maintain_registry::<super::rpm::Rpm>(state, now).await;

    maintain_registry::<super::deb::Deb>(state, now).await;
}

async fn maintain_registry<R: HostedRegistry>(state: &AppState, now: i64) {
    let registry = R::REGISTRY.as_str();

    let prefix = registry_root(R::REGISTRY);

    let keys = match internal_keys(&state.storage, &prefix).await {
        Ok(keys) => keys,
        Err(error) => {
            tracing::warn!(registry, error = %error, "package transactions not maintained");

            return;
        }
    };

    let transactions: BTreeSet<(&str, &str)> = keys
        .iter()
        .filter_map(|key| transaction_file(&prefix, key))
        .map(|(repo, id, _)| (repo, id))
        .filter(|(repo, _)| repo_upstream(R::proxies(&state.config), repo).is_none())
        .collect();

    for (repo, id) in transactions {
        let lock = state.publish_lock(&R::publish_lock_key(repo));

        let _guard = lock.lock().await;

        let transaction = Transaction::new::<R>(&state.storage, repo, id);

        if let Err(error) = transaction.maintain::<R>(state, repo, now).await {
            tracing::warn!(registry, repo, id, error = %error, "package transaction not maintained");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
