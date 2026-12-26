use std::{
    fs::File,
    future::Future,
    io::Read,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{header::CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Extension,
};
use tokio::{
    sync::Mutex,
    time::{sleep, timeout},
};

use super::{
    abort, commit, copy_repository, maintain, now_unix, open, CodedRefusal, Copied, HostedRegistry,
    Outcome, Purpose, TransactionId, TransactionState, COPY_SOURCE, HEADER, OPEN_SECS, PREFIX,
    REMEMBERED_SECS,
};
use crate::{
    audit::AuditMode,
    auth::NamespaceAuthority,
    backup::{create_backup, restore_backup},
    cache_ttl,
    config::{registry::RepoProxyEntry, Config, RetentionRule, ScopeEnforcement},
    registry::{deb::Deb, pattern_takeover::pattern_takeovers, rpm::Rpm},
    retention::{hosted, run_retention, RetentionResult, SKIPPED_EXAMPLES},
    test_helpers::{
        body_bytes, create_test_context, create_test_context_in_memory,
        create_test_context_with_config, create_test_context_with_storage,
        create_test_context_with_storage_and_config, mutation_probe, outage_storage, send,
        send_with_headers, TestContext,
    },
    AppState,
};

const ID: &str = "build-42";

const PROXIED_NAMES: [&str; 2] = ["myrepo", "my*"];

#[derive(Clone, Copy)]
enum Kind {
    Rpm,
    Deb,
}

impl Kind {
    fn registry(self) -> &'static str {
        match self {
            Self::Rpm => "rpm",
            Self::Deb => "deb",
        }
    }

    fn index(self) -> &'static str {
        match self {
            Self::Rpm => "repodata/repomd.xml",
            Self::Deb => "Packages",
        }
    }

    fn path(self, name: &str) -> String {
        format!("pool/{name}.{}", self.registry())
    }

    fn paths(self, names: &[&str]) -> Vec<String> {
        names.iter().map(|name| self.path(name)).collect()
    }

    fn body(self, name: &str, version: &str) -> Vec<u8> {
        let name = &name.replace('~', "-");

        match self {
            Self::Rpm => crate::registry::rpm::test_fixtures::build_rpm(name, version),
            Self::Deb => crate::registry::deb::test_fixtures::build_deb(name, version),
        }
    }

    fn staged(self, name: &str) -> (String, String) {
        let path = self.path(name);

        (format!("packages/{path}"), path)
    }

    fn proxy(self, config: &mut Config, name: &str) {
        let proxies = match self {
            Self::Rpm => &mut config.rpm.proxies,
            Self::Deb => &mut config.deb.proxies,
        };

        let upstream = "http://upstream.invalid/{repo}".to_string();

        proxies.insert(name.to_string(), RepoProxyEntry::Simple(upstream));
    }

    fn sidecar(self, name: &str) -> (String, String) {
        let file = format!("{}.json", self.path(name));

        (format!("sidecars/{file}"), format!(".nora-meta/{file}"))
    }
}

struct Repo {
    kind: Kind,
    name: &'static str,
    ctx: Rc<TestContext>,
}

impl Repo {
    fn new(kind: Kind) -> Self {
        Self::on(kind, create_test_context())
    }

    fn on(kind: Kind, ctx: TestContext) -> Self {
        Self {
            kind,
            name: "myrepo",
            ctx: Rc::new(ctx),
        }
    }

    fn sibling(&self, name: &'static str) -> Self {
        Self {
            kind: self.kind,
            name,
            ctx: self.ctx.clone(),
        }
    }

    fn uri(&self, path: &str) -> String {
        format!("/{}/{}/{path}", self.kind.registry(), self.name)
    }

    fn live_key(&self, path: &str) -> String {
        format!("{}/{}/{path}", self.kind.registry(), self.name)
    }

    fn transaction_key(&self, id: &str, file: &str) -> String {
        format!("{PREFIX}{}/{}/{id}/{file}", self.kind.registry(), self.name)
    }

    fn marker_keys(&self, id: &str, states: &[&str]) -> Vec<String> {
        states
            .iter()
            .map(|state| self.transaction_key(id, &format!("{state}.json")))
            .collect()
    }

    fn marker_file(&self, id: &str, state: &str) -> PathBuf {
        self.ctx
            ._tempdir
            .path()
            .join(self.transaction_key(id, &format!("{state}.json")))
    }

    fn age_the_open_marker(&self, id: &str) {
        File::options()
            .write(true)
            .open(self.marker_file(id, "open"))
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
    }

    async fn call(&self, method: Method, path: &str) -> Response {
        send(&self.ctx.app, method, &self.uri(path), "").await
    }

    async fn open(&self, id: &str) -> StatusCode {
        self.call(Method::POST, &format!("-/transactions/{id}"))
            .await
            .status()
    }

    async fn commit(&self, id: &str) -> (StatusCode, String) {
        let response = self
            .call(Method::POST, &format!("-/transactions/{id}/commit"))
            .await;

        let status = response.status();

        let body = body_bytes(response).await;

        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn abort(&self, id: &str) -> StatusCode {
        self.call(Method::DELETE, &format!("-/transactions/{id}"))
            .await
            .status()
    }

    async fn stage(&self, id: &str, name: &str) -> StatusCode {
        self.stage_body(id, name, &self.kind.body(name, "1.0"))
            .await
    }

    async fn stage_body(&self, id: &str, name: &str, body: &[u8]) -> StatusCode {
        self.stage_call(id, name, body).await.status()
    }

    async fn stage_call(&self, id: &str, name: &str, body: &[u8]) -> Response {
        send_with_headers(
            &self.ctx.app,
            Method::PUT,
            &self.uri(&self.kind.path(name)),
            vec![(HEADER, id)],
            body.to_vec(),
        )
        .await
    }

    async fn staged(&self, id: &str, names: &[&str]) {
        self.open(id).await;

        for name in names {
            self.stage(id, name).await;
        }
    }

    async fn stopped_commit(&self, id: &str, names: &[&str]) {
        self.staged(id, names).await;

        self.mark(id, committed(names.len())).await;
    }

    async fn copy_staged_to_live(&self, files: &[(String, String)]) {
        for (staged, live) in files {
            self.ctx
                .state
                .storage
                .copy(
                    &self.transaction_key(ID, staged),
                    &self.live_key(live),
                    None,
                )
                .await
                .unwrap();
        }
    }

    async fn mark(&self, id: &str, state: TransactionState) {
        self.ctx
            .state
            .storage
            .put(
                &self.transaction_key(id, &format!("{}.json", state.name())),
                &serde_json::to_vec(&state).unwrap(),
            )
            .await
            .unwrap();
    }

    async fn upload(&self, name: &str) -> StatusCode {
        self.upload_body(name, &self.kind.body(name, "1.0")).await
    }

    async fn upload_body(&self, name: &str, body: &[u8]) -> StatusCode {
        send(
            &self.ctx.app,
            Method::PUT,
            &self.uri(&self.kind.path(name)),
            body.to_vec(),
        )
        .await
        .status()
    }

    async fn source(&self, names: &[&str]) -> Repo {
        let source = self.sibling("staging");

        for name in names {
            source.upload(name).await;
        }

        source
    }

    async fn copy_call(&self, headers: Vec<(&str, &str)>) -> Response {
        send_with_headers(
            &self.ctx.app,
            Method::POST,
            &self.uri("-/copy"),
            headers,
            "",
        )
        .await
    }

    async fn copy(&self, headers: Vec<(&str, &str)>) -> (StatusCode, String) {
        let response = self.copy_call(headers).await;

        let status = response.status();

        let body = body_bytes(response).await;

        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn copy_from(&self, source: &str) -> (StatusCode, String) {
        self.copy(vec![(COPY_SOURCE, source), (HEADER, ID)]).await
    }

    async fn stage_by_hand(&self, source: &Repo, files: &[(String, String)]) {
        for (staged, live) in files {
            self.ctx
                .state
                .storage
                .copy(
                    &source.live_key(live),
                    &self.transaction_key(ID, staged),
                    None,
                )
                .await
                .unwrap();
        }
    }

    async fn record(&self, name: &str) -> serde_json::Value {
        let (_, sidecar) = self.kind.sidecar(name);

        let record = self.ctx.state.storage.get(&self.live_key(&sidecar)).await;

        serde_json::from_slice(&record.unwrap()).unwrap()
    }

    async fn record_date(&self, name: &str) -> u64 {
        let (_, sidecar) = self.kind.sidecar(name);

        let record = self.ctx.state.storage.stat(&self.live_key(&sidecar)).await;

        record.unwrap().modified
    }

    fn age_the_record(&self, name: &str) {
        let (_, sidecar) = self.kind.sidecar(name);

        File::options()
            .write(true)
            .open(self.ctx._tempdir.path().join(self.live_key(&sidecar)))
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
    }

    fn publish_lock(&self) -> Arc<Mutex<()>> {
        let key = match self.kind {
            Kind::Rpm => Rpm::publish_lock_key(self.name),
            Kind::Deb => Deb::publish_lock_key(self.name),
        };

        self.ctx.state.publish_lock(&key)
    }

    async fn stored(&self) -> Vec<(String, Bytes)> {
        let storage = &self.ctx.state.storage;

        self.bodies(storage.list(&self.live_key("")).await.unwrap())
            .await
    }

    async fn stored_and_staged(&self) -> Vec<(String, Bytes)> {
        let staged = self.bodies(self.internal().await).await;

        [self.stored().await, staged].concat()
    }

    async fn bodies(&self, keys: Vec<String>) -> Vec<(String, Bytes)> {
        let mut bodies = Vec::new();

        for key in keys {
            let body = self.ctx.state.storage.get(&key).await.unwrap();

            bodies.push((key, body));
        }

        bodies
    }

    async fn stopped_copy(&self, source: &Repo, name: &str) {
        self.mark(ID, copying(source.name)).await;

        self.stage_by_hand(source, &[self.kind.sidecar(name), self.kind.staged(name)])
            .await;
    }

    async fn get(&self, name: &str) -> Response {
        self.call(Method::GET, &self.kind.path(name)).await
    }

    async fn head(&self, name: &str, id: Option<&str>) -> StatusCode {
        send_with_headers(
            &self.ctx.app,
            Method::HEAD,
            &self.uri(&self.kind.path(name)),
            id.map(|id| (HEADER, id)).into_iter().collect(),
            "",
        )
        .await
        .status()
    }

    async fn reindex(&self) -> Bytes {
        body_bytes(self.call(Method::POST, "-/reindex").await).await
    }

    async fn retain_none(&self, name_glob: Option<&str>) -> RetentionResult {
        let rule = RetentionRule {
            registry: self.kind.registry().to_string(),
            name_glob: name_glob.map(str::to_string),
            keep_last: Some(0),
            older_than_days: None,
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            remove_empty: true,
        };

        run_retention(
            &self.ctx.state.storage,
            &self.ctx.state.publish_locks,
            self.ctx.state.signer.as_deref(),
            hosted(&[rule], false),
        )
        .await
    }

    async fn taken_by(&self, names: &[&str]) -> usize {
        let proxied = create_test_context_with_config(|config| {
            for name in names {
                self.kind.proxy(config, name);
            }
        });

        pattern_takeovers(&proxied.state.config, &self.ctx.state.storage)
            .await
            .unwrap()
            .len()
    }

    async fn internal(&self) -> Vec<String> {
        self.ctx.state.storage.list_internal(PREFIX).await.unwrap()
    }

    async fn text(&self, path: &str) -> String {
        let body = body_bytes(self.call(Method::GET, path).await).await;

        String::from_utf8(body.to_vec()).unwrap()
    }

    async fn indexed(&self) -> Vec<String> {
        let index = self.text(self.kind.index()).await;

        match self.kind {
            Kind::Rpm => self.primary_hrefs(&index).await,
            Kind::Deb => filenames(&index),
        }
    }

    async fn primary_hrefs(&self, repomd: &str) -> Vec<String> {
        let files = crate::registry::rpm::location_hrefs(repomd);

        let primary = files.iter().find(|file| file.contains("primary")).unwrap();

        let gz = body_bytes(self.call(Method::GET, primary).await).await;

        let mut xml = String::new();

        flate2::read::GzDecoder::new(&gz[..])
            .read_to_string(&mut xml)
            .unwrap();

        crate::registry::rpm::location_hrefs(&xml)
    }
}

fn filenames(packages: &str) -> Vec<String> {
    packages
        .lines()
        .filter_map(|line| line.strip_prefix("Filename: "))
        .map(str::to_string)
        .collect()
}

fn committed(packages: usize) -> TransactionState {
    TransactionState::Committed {
        at: now_unix(),
        outcome: Outcome {
            packages,
            copied: None,
        },
    }
}

async fn wait_for_calls(lock: &Arc<Mutex<()>>, calls: usize) {
    let holders = calls + 2;

    while Arc::strong_count(lock) < holders {
        sleep(Duration::from_millis(1)).await;
    }
}

async fn in_time<T>(calls: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(30), calls).await.unwrap()
}

fn copying(source: &str) -> TransactionState {
    TransactionState::Open {
        purpose: Purpose::CopyOf(source.to_string()),
    }
}

fn proxying(kind: Kind, name: &str) -> Repo {
    let ctx = create_test_context_with_config(|config| kind.proxy(config, name));

    Repo::on(kind, ctx)
}

fn copied(packages: usize, present: usize) -> (StatusCode, String) {
    (
        StatusCode::OK,
        format!(r#"{{"packages":{packages},"present":{present}}}"#),
    )
}

fn refused(status: StatusCode, error: &str) -> (StatusCode, String) {
    (status, error.to_string())
}

fn coded((status, body): (StatusCode, String)) -> (StatusCode, String) {
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();

    refused(status, body["error"].as_str().unwrap())
}

async fn coded_json(response: Response) -> (StatusCode, String) {
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");

    let status = response.status();

    let body = body_bytes(response).await;

    coded((status, String::from_utf8(body.to_vec()).unwrap()))
}

async fn out_of_scope<R: HostedRegistry>(state: &AppState) -> [StatusCode; 4] {
    let state = || State(state.clone());

    let path = || Path(("otherrepo".to_string(), ID.to_string()));

    let authority = || {
        Extension(NamespaceAuthority::from_oidc_scope(
            "ci",
            &["myrepo".to_string()],
            ScopeEnforcement::Enforce,
        ))
    };

    let copy_headers = HeaderMap::from_iter([
        (
            HeaderName::from_static(HEADER),
            HeaderValue::from_static(ID),
        ),
        (
            HeaderName::from_static(COPY_SOURCE),
            HeaderValue::from_static("myrepo"),
        ),
    ]);

    [
        copy_repository::<R>(
            state(),
            Path("otherrepo".to_string()),
            authority(),
            None,
            copy_headers,
        )
        .await,
        open::<R>(state(), path(), authority()).await,
        commit::<R>(state(), path(), authority(), None).await,
        abort::<R>(state(), path(), authority(), None).await,
    ]
    .map(|answer| answer.into_response().status())
}

macro_rules! on_each_registry {
    ($($case:ident,)*) => {
        mod rpm {
            $(
                #[tokio::test]
                async fn $case() {
                    super::$case(super::Kind::Rpm).await;
                }
            )*
        }

        mod deb {
            $(
                #[tokio::test]
                async fn $case() {
                    super::$case(super::Kind::Deb).await;
                }
            )*
        }
    };
}

on_each_registry! {
    a_staged_package_is_not_in_the_index,
    a_staged_package_is_not_served,
    a_head_with_no_header_does_not_see_a_staged_package,
    a_head_with_the_header_sees_a_staged_package,
    a_head_with_the_header_sees_a_published_package,
    a_head_with_the_header_of_another_transaction_is_404,
    a_head_makes_no_state,
    a_commit_puts_each_package_in_the_index,
    a_committed_package_is_served,
    a_commit_leaves_only_the_markers,
    a_second_commit_answers_the_same,
    a_commit_of_an_id_that_is_not_open_is_404,
    a_commit_with_no_package_answers_zero,
    a_commit_of_many_packages_rebuilds_the_index_one_time,
    an_open_of_an_open_or_a_committed_id_is_200,
    an_open_of_a_committed_id_keeps_it_committed,
    a_stage_onto_a_published_path_is_409,
    a_stage_with_an_id_that_is_not_open_is_404,
    a_stage_with_an_id_that_is_not_open_stores_nothing,
    a_repeated_stage_replaces_the_staged_package,
    the_first_commit_of_a_path_that_two_transactions_stage_wins,
    a_plain_upload_replaces_a_published_package,
    an_abort_removes_every_key_of_the_transaction,
    a_commit_after_an_abort_is_404,
    an_abort_of_a_committed_id_is_409,
    an_abort_of_an_unknown_id_is_204,
    a_plain_upload_completes_a_commit_that_stopped_after_its_marker,
    a_commit_marker_with_no_hash_pin_yet_is_completed,
    a_second_commit_completes_a_commit_that_stopped_after_its_marker,
    a_second_commit_completes_a_commit_that_stopped_before_its_index_rebuild,
    a_commit_that_stopped_between_a_sidecar_and_its_package_is_completed,
    a_commit_that_stopped_before_it_dropped_the_staged_pair_is_completed,
    a_delete_after_a_stopped_commit_removes_the_package,
    a_retention_run_after_a_stopped_commit_removes_the_package,
    a_retention_run_names_a_repository_whose_commits_it_cannot_complete,
    a_reindex_completes_a_stopped_commit_before_it_reconciles,
    a_transaction_expires_a_day_after_its_last_change,
    an_expired_id_answers_410,
    an_abort_forgets_an_expired_id,
    a_stage_moves_the_expiry,
    an_open_moves_the_expiry,
    a_new_transaction_does_not_expire,
    the_maintenance_completes_a_stopped_commit,
    a_commit_is_remembered_for_thirty_days,
    an_old_published_or_expired_id_is_forgotten,
    a_reindex_does_not_see_a_staged_package,
    retention_does_not_plan_a_staged_package,
    a_staged_package_does_not_keep_an_empty_repository,
    a_package_name_that_an_object_store_encodes_is_committed,
    a_bad_id_is_400,
    a_proxied_repository_has_no_transactions,
    the_maintenance_leaves_the_transactions_of_a_proxied_repository,
    the_start_check_of_a_pattern_counts_an_unfinished_transaction,
    the_namespace_scope_refuses_each_write_route,
    a_backup_keeps_an_open_transaction,
    a_copy_publishes_each_package_of_the_source,
    a_copied_package_has_the_bytes_of_the_source,
    a_copy_keeps_the_packages_of_the_target,
    a_copy_counts_the_same_bytes_in_the_target_as_present,
    a_copy_onto_other_bytes_is_409_and_changes_nothing,
    a_copy_onto_a_package_with_no_sidecar_is_409,
    a_copy_onto_other_bytes_of_a_stopped_commit_is_409,
    a_copy_does_not_change_the_source,
    a_copy_writes_new_records_and_keeps_the_dates_of_the_source,
    a_copy_keeps_the_record_of_a_present_package,
    a_copy_replaces_other_bytes_that_the_transaction_holds,
    a_copy_of_many_packages_rebuilds_the_index_one_time,
    a_repeated_copy_answers_the_same_after_the_source_is_gone,
    a_copy_that_stopped_between_two_packages_is_completed,
    a_repeated_copy_writes_only_what_the_transaction_does_not_hold,
    a_copy_that_stopped_after_its_marker_is_completed,
    a_copy_of_a_package_that_left_the_source_changes_nothing,
    a_copy_of_a_package_that_changes_in_the_source_changes_nothing,
    a_repeated_copy_reads_a_changed_source_again,
    a_repeated_copy_drops_what_left_the_source,
    a_copy_with_an_id_that_is_open_for_uploads_is_409_and_changes_nothing,
    a_copy_with_an_id_that_is_open_for_another_source_is_409_and_changes_nothing,
    an_id_that_is_open_for_a_copy_takes_no_open_upload_or_commit,
    an_abort_removes_an_open_copy,
    a_copy_of_an_unknown_or_an_empty_source_is_404_and_makes_no_state,
    a_copy_with_a_bad_source_or_a_bad_id_is_400,
    a_copy_from_or_to_a_proxied_repository_is_409,
    the_start_check_of_a_pattern_counts_a_stopped_copy,
    a_copy_of_a_changed_source_is_refused_as_json,
    a_copy_onto_other_bytes_is_refused_as_json,
    each_transaction_call_is_refused_as_json,
    an_upload_to_a_proxied_repository_has_a_code_only_in_a_transaction,
    a_copy_with_an_expired_id_is_410,
    a_copy_with_an_id_that_uploads_committed_is_410,
    a_copy_with_the_id_of_a_copy_of_another_source_is_409_and_changes_nothing,
    a_copy_of_a_package_name_that_an_object_store_encodes_is_published,
    a_copy_writes_one_audit_entry,
    a_copy_completes_a_stopped_commit_of_the_source,
    a_copy_that_cannot_complete_the_source_or_the_target_is_500_and_stages_nothing,
    a_write_to_the_source_waits_for_the_copy,
    two_copies_in_opposite_directions_both_end,
}

async fn a_staged_package_is_not_in_the_index(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload("a").await;

    repo.staged(ID, &["b"]).await;

    assert_eq!(repo.indexed().await, kind.paths(&["a"]));
}

async fn a_staged_package_is_not_served(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    assert_eq!(repo.get("a").await.status(), StatusCode::NOT_FOUND);
}

async fn a_head_with_no_header_does_not_see_a_staged_package(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    assert_eq!(repo.head("a", None).await, StatusCode::NOT_FOUND);
}

async fn a_head_with_the_header_sees_a_staged_package(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    assert_eq!(repo.head("a", Some(ID)).await, StatusCode::OK);
}

async fn a_head_with_the_header_sees_a_published_package(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload("a").await;

    assert_eq!(repo.head("a", Some(ID)).await, StatusCode::OK);
}

async fn a_head_with_the_header_of_another_transaction_is_404(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    assert_eq!(
        repo.head("a", Some("build-43")).await,
        StatusCode::NOT_FOUND
    );
}

async fn a_head_makes_no_state(kind: Kind) {
    let repo = Repo::new(kind);

    repo.head("a", Some(ID)).await;

    assert_eq!(repo.internal().await, [""; 0]);
}

async fn a_commit_puts_each_package_in_the_index(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload("a").await;

    repo.staged(ID, &["b", "c"]).await;

    repo.commit(ID).await;

    assert_eq!(repo.indexed().await, kind.paths(&["a", "b", "c"]));
}

async fn a_committed_package_is_served(kind: Kind) {
    let repo = Repo::new(kind);

    let body = kind.body("a", "1.0");

    repo.open(ID).await;

    repo.stage_body(ID, "a", &body).await;

    repo.commit(ID).await;

    assert!(body_bytes(repo.get("a").await).await == body);
}

async fn a_commit_leaves_only_the_markers(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    repo.commit(ID).await;

    assert_eq!(
        repo.internal().await,
        repo.marker_keys(ID, &["committed", "open", "published"])
    );
}

async fn a_second_commit_answers_the_same(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a", "b"]).await;

    let first = repo.commit(ID).await;

    assert_eq!(
        [first, repo.commit(ID).await],
        [(); 2].map(|()| (StatusCode::OK, r#"{"packages":2}"#.to_string()))
    );
}

async fn a_commit_of_an_id_that_is_not_open_is_404(kind: Kind) {
    let repo = Repo::new(kind);

    assert_eq!(
        coded(repo.commit(ID).await),
        refused(StatusCode::NOT_FOUND, "not_open")
    );
}

async fn a_commit_with_no_package_answers_zero(kind: Kind) {
    let repo = Repo::new(kind);

    repo.open(ID).await;

    assert_eq!(repo.commit(ID).await.1, r#"{"packages":0}"#);
}

async fn a_commit_of_many_packages_rebuilds_the_index_one_time(kind: Kind) {
    let dir = tempfile::tempdir().unwrap();

    let (storage, probe) = mutation_probe(dir.path().to_str().unwrap());

    let repo = Repo::on(kind, create_test_context_with_storage(storage));

    repo.staged(ID, &["a", "b", "c"]).await;

    probe.forget_mutations().await;

    repo.commit(ID).await;

    let index = ("put", repo.live_key(kind.index()));

    let rebuilds = probe
        .mutations()
        .await
        .into_iter()
        .filter(|mutation| *mutation == index)
        .count();

    assert_eq!(rebuilds, 1);
}

async fn an_open_of_an_open_or_a_committed_id_is_200(kind: Kind) {
    let repo = Repo::new(kind);

    let mut answers = vec![repo.open(ID).await, repo.open(ID).await];

    repo.commit(ID).await;

    answers.push(repo.open(ID).await);

    assert_eq!(answers, [StatusCode::OK; 3]);
}

async fn an_open_of_a_committed_id_keeps_it_committed(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    repo.commit(ID).await;

    repo.open(ID).await;

    assert_eq!(repo.stage(ID, "b").await, StatusCode::GONE);
}

async fn a_stage_onto_a_published_path_is_409(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload("a").await;

    repo.open(ID).await;

    assert_eq!(repo.stage(ID, "a").await, StatusCode::CONFLICT);
}

async fn a_stage_with_an_id_that_is_not_open_is_404(kind: Kind) {
    let repo = Repo::new(kind);

    assert_eq!(repo.stage(ID, "a").await, StatusCode::NOT_FOUND);
}

async fn a_stage_with_an_id_that_is_not_open_stores_nothing(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stage(ID, "a").await;

    assert_eq!(repo.internal().await, [""; 0]);
}

async fn a_repeated_stage_replaces_the_staged_package(kind: Kind) {
    let repo = Repo::new(kind);

    let second = kind.body("a", "2.0");

    repo.staged(ID, &["a"]).await;

    repo.stage_body(ID, "a", &second).await;

    repo.commit(ID).await;

    assert!(body_bytes(repo.get("a").await).await == second);
}

async fn the_first_commit_of_a_path_that_two_transactions_stage_wins(kind: Kind) {
    let repo = Repo::new(kind);

    let first = kind.body("a", "1.0");

    repo.open("build-1").await;

    repo.stage_body("build-1", "a", &first).await;

    repo.open("build-2").await;

    repo.stage_body("build-2", "a", &kind.body("a", "2.0"))
        .await;

    repo.commit("build-1").await;

    repo.commit("build-2").await;

    assert!(body_bytes(repo.get("a").await).await == first);
}

async fn a_plain_upload_replaces_a_published_package(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    repo.commit(ID).await;

    assert_eq!(repo.upload("a").await, StatusCode::CREATED);
}

async fn an_abort_removes_every_key_of_the_transaction(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    repo.abort(ID).await;

    assert_eq!(repo.internal().await, [""; 0]);
}

async fn a_commit_after_an_abort_is_404(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    repo.abort(ID).await;

    assert_eq!(repo.commit(ID).await.0, StatusCode::NOT_FOUND);
}

async fn an_abort_of_a_committed_id_is_409(kind: Kind) {
    let repo = Repo::new(kind);

    repo.open(ID).await;

    repo.commit(ID).await;

    assert_eq!(repo.abort(ID).await, StatusCode::CONFLICT);
}

async fn an_abort_of_an_unknown_id_is_204(kind: Kind) {
    let repo = Repo::new(kind);

    assert_eq!(repo.abort(ID).await, StatusCode::NO_CONTENT);
}

async fn a_plain_upload_completes_a_commit_that_stopped_after_its_marker(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_commit(ID, &["a", "b"]).await;

    repo.upload("c").await;

    assert_eq!(repo.indexed().await, kind.paths(&["a", "b", "c"]));
}

async fn a_commit_marker_with_no_hash_pin_yet_is_completed(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    std::fs::write(
        repo.marker_file(ID, "committed"),
        serde_json::to_vec(&committed(1)).unwrap(),
    )
    .unwrap();

    repo.upload("b").await;

    assert_eq!(repo.indexed().await, kind.paths(&["a", "b"]));
}

async fn a_second_commit_completes_a_commit_that_stopped_after_its_marker(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_commit(ID, &["a", "b"]).await;

    repo.commit(ID).await;

    assert_eq!(repo.indexed().await, kind.paths(&["a", "b"]));
}

async fn a_second_commit_completes_a_commit_that_stopped_before_its_index_rebuild(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    repo.commit(ID).await;

    for key in repo
        .marker_keys(ID, &["published"])
        .into_iter()
        .chain([repo.live_key(kind.index())])
    {
        repo.ctx.state.storage.delete(&key).await.unwrap();
    }

    repo.commit(ID).await;

    assert_eq!(repo.indexed().await, kind.paths(&["a"]));
}

async fn a_commit_that_stopped_between_a_sidecar_and_its_package_is_completed(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_commit(ID, &["a"]).await;

    repo.copy_staged_to_live(&[kind.sidecar("a")]).await;

    repo.upload("b").await;

    assert_eq!(repo.indexed().await, kind.paths(&["a", "b"]));
}

async fn a_commit_that_stopped_before_it_dropped_the_staged_pair_is_completed(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_commit(ID, &["a"]).await;

    repo.copy_staged_to_live(&[kind.sidecar("a"), kind.staged("a")])
        .await;

    repo.upload("b").await;

    assert_eq!(repo.indexed().await, kind.paths(&["a", "b"]));
}

async fn a_delete_after_a_stopped_commit_removes_the_package(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_commit(ID, &["a", "b"]).await;

    repo.copy_staged_to_live(&[kind.sidecar("a"), kind.staged("a")])
        .await;

    let deleted = repo.call(Method::DELETE, &kind.path("a")).await.status();

    assert_eq!(
        (deleted, repo.get("a").await.status(), repo.indexed().await),
        (
            StatusCode::NO_CONTENT,
            StatusCode::NOT_FOUND,
            kind.paths(&["b"])
        )
    );
}

async fn a_retention_run_after_a_stopped_commit_removes_the_package(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_commit(ID, &["a", "b"]).await;

    repo.copy_staged_to_live(&[kind.sidecar("a"), kind.staged("a")])
        .await;

    repo.retain_none(Some("myrepo/*/a")).await;

    assert_eq!(
        (repo.get("a").await.status(), repo.indexed().await),
        (StatusCode::NOT_FOUND, kind.paths(&["b"]))
    );
}

async fn a_retention_run_names_a_repository_whose_commits_it_cannot_complete(kind: Kind) {
    let (storage, outage) = outage_storage();

    let repo = Repo::on(kind, create_test_context_with_storage(storage));

    let registry = kind.registry();

    let packages =
        ["myrepo", "otherrepo"].map(|name| format!("/{registry}/{name}/pool/a.{registry}"));

    for package in &packages {
        send(&repo.ctx.app, Method::PUT, package, kind.body("a", "1.0")).await;
    }

    outage.fail_listings_of(&format!("{PREFIX}{registry}/myrepo/"));

    let report = repo
        .retain_none(None)
        .await
        .skipped_report(SKIPPED_EXAMPLES)
        .join("\n");

    let mut answers = Vec::new();

    for package in &packages {
        answers.push(send(&repo.ctx.app, Method::GET, package, "").await.status());
    }

    assert_eq!(answers, [StatusCode::OK, StatusCode::NOT_FOUND]);

    let cause = format!("list {PREFIX}{registry}/myrepo/");

    for says in [format!("`{registry}:myrepo`"), cause] {
        assert!(report.contains(&says), "lacks {says:?}: {report}");
    }
}

async fn a_reindex_completes_a_stopped_commit_before_it_reconciles(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_commit(ID, &["a"]).await;

    repo.copy_staged_to_live(&[kind.sidecar("a")]).await;

    let reindexed: serde_json::Value = serde_json::from_slice(&repo.reindex().await).unwrap();

    assert_eq!(
        (&reindexed["packages"], &reindexed["orphans_removed"]),
        (&1.into(), &0.into())
    );
}

async fn a_transaction_expires_a_day_after_its_last_change(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    maintain(&repo.ctx.state, now_unix() + OPEN_SECS).await;

    assert_eq!(
        repo.internal().await,
        repo.marker_keys(ID, &["expired", "open"])
    );
}

async fn an_expired_id_answers_410(kind: Kind) {
    let repo = Repo::new(kind);

    repo.mark(ID, TransactionState::Expired { at: now_unix() })
        .await;

    assert_eq!(
        [
            repo.open(ID).await,
            repo.stage(ID, "a").await,
            repo.commit(ID).await.0
        ],
        [StatusCode::GONE; 3]
    );
}

async fn an_abort_forgets_an_expired_id(kind: Kind) {
    let repo = Repo::new(kind);

    repo.mark(ID, TransactionState::Expired { at: now_unix() })
        .await;

    repo.abort(ID).await;

    assert_eq!(repo.internal().await, [""; 0]);
}

async fn a_stage_moves_the_expiry(kind: Kind) {
    let repo = Repo::new(kind);

    repo.open(ID).await;

    repo.age_the_open_marker(ID);

    repo.stage(ID, "a").await;

    maintain(&repo.ctx.state, now_unix()).await;

    assert_eq!(repo.head("a", Some(ID)).await, StatusCode::OK);
}

async fn an_open_moves_the_expiry(kind: Kind) {
    let repo = Repo::new(kind);

    repo.open(ID).await;

    repo.age_the_open_marker(ID);

    repo.open(ID).await;

    maintain(&repo.ctx.state, now_unix()).await;

    assert_eq!(repo.stage(ID, "a").await, StatusCode::CREATED);
}

async fn a_new_transaction_does_not_expire(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    maintain(&repo.ctx.state, now_unix() + OPEN_SECS - 60).await;

    assert_eq!(repo.head("a", Some(ID)).await, StatusCode::OK);
}

async fn the_maintenance_completes_a_stopped_commit(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_commit(ID, &["a"]).await;

    maintain(&repo.ctx.state, now_unix() + REMEMBERED_SECS).await;

    assert_eq!(repo.indexed().await, kind.paths(&["a"]));
}

async fn a_commit_is_remembered_for_thirty_days(kind: Kind) {
    let repo = Repo::new(kind);

    repo.open(ID).await;

    repo.commit(ID).await;

    maintain(&repo.ctx.state, now_unix() + REMEMBERED_SECS - 60).await;

    assert_eq!(repo.commit(ID).await.0, StatusCode::OK);
}

async fn an_old_published_or_expired_id_is_forgotten(kind: Kind) {
    let repo = Repo::new(kind);

    repo.mark(
        "build-1",
        TransactionState::Published {
            at: 0,
            outcome: Outcome {
                packages: 1,
                copied: None,
            },
        },
    )
    .await;

    repo.mark("build-2", TransactionState::Expired { at: 0 })
        .await;

    maintain(&repo.ctx.state, REMEMBERED_SECS).await;

    assert_eq!(repo.internal().await, [""; 0]);
}

async fn a_reindex_does_not_see_a_staged_package(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload("a").await;

    repo.staged(ID, &["b"]).await;

    repo.reindex().await;

    assert_eq!(repo.indexed().await, kind.paths(&["a"]));
}

async fn retention_does_not_plan_a_staged_package(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    assert_eq!(repo.retain_none(None).await.planned, 0);
}

async fn a_staged_package_does_not_keep_an_empty_repository(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload("a").await;

    repo.staged(ID, &["b"]).await;

    assert_eq!(
        repo.retain_none(None).await.empty_repositories,
        [format!("{}:myrepo", kind.registry())]
    );
}

async fn a_package_name_that_an_object_store_encodes_is_committed(kind: Kind) {
    let repo = Repo::on(kind, create_test_context_in_memory(|_| {}));

    repo.staged(ID, &["a-1.0~rc1"]).await;

    repo.commit(ID).await;

    assert_eq!(repo.indexed().await, kind.paths(&["a-1.0~rc1"]));
}

async fn a_bad_id_is_400(kind: Kind) {
    let repo = Repo::new(kind);

    assert_eq!(
        [
            repo.open("a..b").await,
            repo.commit(".a").await.0,
            repo.abort("a%2Fb").await,
            repo.stage("a b", "a").await,
            repo.head("a", Some("a b")).await,
        ],
        [StatusCode::BAD_REQUEST; 5]
    );
}

async fn a_proxied_repository_has_no_transactions(kind: Kind) {
    for name in PROXIED_NAMES {
        let repo = proxying(kind, name);

        assert_eq!(repo.open(ID).await, StatusCode::CONFLICT, "{name}");
    }
}

async fn the_maintenance_leaves_the_transactions_of_a_proxied_repository(kind: Kind) {
    for name in PROXIED_NAMES {
        let repo = Repo::on(kind, create_test_context_in_memory(|_| {}));

        repo.stopped_commit(ID, &["a"]).await;

        let before = repo.internal().await;

        let storage = repo.ctx.state.storage.clone();

        let proxied =
            create_test_context_with_storage_and_config(storage, |config| kind.proxy(config, name));

        maintain(&proxied.state, now_unix()).await;

        assert_eq!(repo.internal().await, before, "{name}");
    }
}

async fn the_start_check_of_a_pattern_counts_an_unfinished_transaction(kind: Kind) {
    let repo = Repo::new(kind);

    repo.open("expires").await;

    assert_eq!(
        (
            repo.taken_by(&["my*"]).await,
            repo.taken_by(&["my*", "myrepo"]).await
        ),
        (1, 0)
    );

    maintain(&repo.ctx.state, now_unix() + OPEN_SECS).await;

    assert_eq!(repo.taken_by(&["my*"]).await, 0);

    repo.stopped_commit(ID, &["a"]).await;

    assert_eq!(
        (
            repo.taken_by(&["my*"]).await,
            repo.taken_by(&["my*", "myrepo"]).await
        ),
        (1, 0)
    );

    repo.commit(ID).await;

    assert_eq!(repo.taken_by(&["my*"]).await, 1);

    repo.call(Method::DELETE, &kind.path("a")).await;

    assert_eq!(repo.taken_by(&["my*"]).await, 0);
}

async fn the_start_check_of_a_pattern_counts_a_stopped_copy(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    assert_eq!(repo.taken_by(&["my*"]).await, 0);

    repo.stopped_copy(&source, "a").await;

    assert_eq!(repo.taken_by(&["my*"]).await, 1);

    repo.abort(ID).await;

    assert_eq!(repo.taken_by(&["my*"]).await, 0);

    repo.copy_from("staging").await;

    assert_eq!(repo.taken_by(&["my*"]).await, 1);
}

async fn the_namespace_scope_refuses_each_write_route(kind: Kind) {
    let repo = Repo::new(kind);

    let answers = match kind {
        Kind::Rpm => out_of_scope::<Rpm>(&repo.ctx.state).await,
        Kind::Deb => out_of_scope::<Deb>(&repo.ctx.state).await,
    };

    assert_eq!(answers, [StatusCode::FORBIDDEN; 4]);
}

async fn a_backup_keeps_an_open_transaction(kind: Kind) {
    let repo = Repo::new(kind);

    repo.staged(ID, &["a"]).await;

    let dir = tempfile::tempdir().unwrap();

    let archive = dir.path().join("backup.tar.gz");

    create_backup(&repo.ctx.state.storage, &archive)
        .await
        .unwrap();

    let restored = Repo::new(kind);

    restore_backup(&restored.ctx.state.storage, &archive)
        .await
        .unwrap();

    restored.commit(ID).await;

    assert_eq!(restored.indexed().await, kind.paths(&["a"]));
}

#[test]
fn an_id_is_1_to_64_safe_characters_with_no_dot_first() {
    let long = "a".repeat(65);

    let refused = ["", ".a", "a..b", "a/b", "a b", "a~b", "é", &long];

    let taken = ["a", "build-42", "A.b_c-1", &long[1..]];

    assert_eq!(
        (
            refused.map(|id| TransactionId::parse(id).is_some()),
            taken.map(|id| TransactionId::parse(id).is_some())
        ),
        ([false; 8], [true; 4])
    );
}

#[tokio::test]
async fn a_commit_publishes_each_distribution_of_a_deb_repository() {
    let repo = Repo::new(Kind::Deb);

    repo.open(ID).await;

    for distribution in ["bookworm", "trixie"] {
        send_with_headers(
            &repo.ctx.app,
            Method::PUT,
            &repo.uri(&format!(
                "pool/{distribution}.deb?distribution={distribution}"
            )),
            vec![(HEADER, ID)],
            Kind::Deb.body("a", "1.0"),
        )
        .await;
    }

    repo.commit(ID).await;

    let mut indexed = Vec::new();

    for distribution in ["bookworm", "trixie"] {
        let index = format!("dists/{distribution}/main/binary-amd64/Packages");

        indexed.extend(filenames(&repo.text(&index).await));
    }

    assert_eq!(indexed, ["pool/bookworm.deb", "pool/trixie.deb"]);
}

async fn a_copy_publishes_each_package_of_the_source(kind: Kind) {
    let repo = Repo::new(kind);

    repo.source(&["a", "b"]).await;

    assert_eq!(
        (repo.copy_from("staging").await, repo.indexed().await),
        (copied(2, 0), kind.paths(&["a", "b"]))
    );
}

async fn a_copied_package_has_the_bytes_of_the_source(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    repo.copy_from("staging").await;

    assert!(body_bytes(repo.get("a").await).await == body_bytes(source.get("a").await).await);
}

async fn a_copy_keeps_the_packages_of_the_target(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload("b").await;

    repo.source(&["a"]).await;

    repo.copy_from("staging").await;

    assert_eq!(repo.indexed().await, kind.paths(&["a", "b"]));
}

async fn a_copy_counts_the_same_bytes_in_the_target_as_present(kind: Kind) {
    let repo = Repo::new(kind);

    let body = kind.body("a", "1.0");

    repo.upload_body("a", &body).await;

    repo.source(&["b"]).await.upload_body("a", &body).await;

    assert_eq!(
        (repo.copy_from("staging").await, repo.indexed().await),
        (copied(1, 1), kind.paths(&["a", "b"]))
    );
}

async fn a_copy_onto_other_bytes_is_409_and_changes_nothing(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload_body("a", &kind.body("a", "2.0")).await;

    repo.source(&["a", "b"]).await;

    let before = repo.stored().await;

    let answer = coded(repo.copy_from("staging").await);

    assert_eq!(
        (
            answer,
            repo.stored().await == before,
            repo.internal().await.len()
        ),
        (
            refused(StatusCode::CONFLICT, "published_with_other_bytes"),
            true,
            0
        )
    );
}

async fn a_copy_onto_a_package_with_no_sidecar_is_409(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    repo.ctx
        .state
        .storage
        .copy(
            &source.live_key(&kind.path("a")),
            &repo.live_key(&kind.path("a")),
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        coded(repo.copy_from("staging").await),
        refused(StatusCode::CONFLICT, "published_with_other_bytes")
    );
}

async fn a_copy_onto_other_bytes_of_a_stopped_commit_is_409(kind: Kind) {
    let repo = Repo::new(kind);

    repo.open("build-1").await;

    repo.stage_body("build-1", "a", &kind.body("a", "2.0"))
        .await;

    repo.mark("build-1", committed(1)).await;

    repo.source(&["a"]).await;

    assert_eq!(
        coded(repo.copy_from("staging").await),
        refused(StatusCode::CONFLICT, "published_with_other_bytes")
    );
}

async fn a_copy_does_not_change_the_source(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a", "b"]).await;

    let before = source.stored().await;

    repo.copy_from("staging").await;

    assert!(source.stored().await == before);
}

async fn a_copy_writes_new_records_and_keeps_the_dates_of_the_source(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    source.age_the_record("a");

    let start = cache_ttl::now_unix();

    repo.copy_from("staging").await;

    assert_eq!(
        (
            source.record_date("a").await,
            repo.record_date("a").await >= start
        ),
        (0, true)
    );
}

async fn a_copy_keeps_the_record_of_a_present_package(kind: Kind) {
    let repo = Repo::new(kind);

    let body = kind.body("a", "1.0");

    repo.upload_body("a", &body).await;

    repo.source(&["b"]).await.upload_body("a", &body).await;

    repo.age_the_record("a");

    let before = repo.record("a").await;

    repo.copy_from("staging").await;

    assert_eq!(
        (repo.record_date("a").await, repo.record("a").await),
        (0, before)
    );
}

async fn a_copy_replaces_other_bytes_that_the_transaction_holds(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    let old = repo.sibling("old");

    old.upload_body("a", &kind.body("a", "2.0")).await;

    repo.mark(ID, copying("staging")).await;

    repo.stage_by_hand(&old, &[kind.sidecar("a"), kind.staged("a")])
        .await;

    repo.copy_from("staging").await;

    let digest = |record: serde_json::Value| match kind {
        Kind::Rpm => record["pkgid"].clone(),
        Kind::Deb => record["sha256"].clone(),
    };

    assert!(
        (
            digest(repo.record("a").await),
            body_bytes(repo.get("a").await).await
        ) == (
            digest(source.record("a").await),
            body_bytes(source.get("a").await).await
        )
    );
}

async fn a_copy_of_many_packages_rebuilds_the_index_one_time(kind: Kind) {
    let dir = tempfile::tempdir().unwrap();

    let (storage, probe) = mutation_probe(dir.path().to_str().unwrap());

    let repo = Repo::on(kind, create_test_context_with_storage(storage));

    repo.source(&["a", "b", "c"]).await;

    probe.forget_mutations().await;

    repo.copy_from("staging").await;

    let index = ("put", repo.live_key(kind.index()));

    let rebuilds = probe
        .mutations()
        .await
        .into_iter()
        .filter(|mutation| *mutation == index)
        .count();

    assert_eq!(rebuilds, 1);
}

async fn a_repeated_copy_answers_the_same_after_the_source_is_gone(kind: Kind) {
    let repo = Repo::new(kind);

    let body = kind.body("a", "1.0");

    repo.upload_body("a", &body).await;

    let source = repo.source(&["b"]).await;

    source.upload_body("a", &body).await;

    let first = repo.copy_from("staging").await;

    source.retain_none(None).await;

    assert_eq!(
        (repo.copy_from("staging").await, first),
        (copied(1, 1), copied(1, 1))
    );
}

async fn a_copy_that_stopped_between_two_packages_is_completed(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a", "b"]).await;

    repo.mark(ID, copying("staging")).await;

    repo.stage_by_hand(
        &source,
        &[kind.sidecar("a"), kind.staged("a"), kind.sidecar("b")],
    )
    .await;

    assert_eq!(
        (repo.copy_from("staging").await, repo.indexed().await),
        (copied(2, 0), kind.paths(&["a", "b"]))
    );
}

async fn a_repeated_copy_writes_only_what_the_transaction_does_not_hold(kind: Kind) {
    let dir = tempfile::tempdir().unwrap();

    let (storage, probe) = mutation_probe(dir.path().to_str().unwrap());

    let repo = Repo::on(kind, create_test_context_with_storage(storage));

    let source = repo.source(&["a", "b"]).await;

    repo.mark(ID, copying("staging")).await;

    repo.stage_by_hand(
        &source,
        &[kind.sidecar("a"), kind.staged("a"), kind.sidecar("b")],
    )
    .await;

    probe.forget_mutations().await;

    repo.copy_from("staging").await;

    let staged: Vec<_> = probe
        .mutations()
        .await
        .into_iter()
        .filter(|(change, key)| {
            *change != "delete" && key.starts_with(PREFIX) && key.contains("/pool/")
        })
        .map(|(_, key)| key)
        .collect();

    assert_eq!(staged, [repo.transaction_key(ID, &kind.staged("b").0)]);
}

async fn a_copy_that_stopped_after_its_marker_is_completed(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    repo.stage_by_hand(&source, &[kind.sidecar("a"), kind.staged("a")])
        .await;

    let outcome = Outcome {
        packages: 1,
        copied: Some(Copied {
            source: "staging".to_string(),
            present: 3,
        }),
    };

    repo.mark(ID, TransactionState::Committed { at: 0, outcome })
        .await;

    assert_eq!(
        (repo.copy_from("staging").await, repo.indexed().await),
        (copied(1, 3), kind.paths(&["a"]))
    );
}

async fn a_copy_of_a_package_that_left_the_source_changes_nothing(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a", "b"]).await;

    source
        .ctx
        .state
        .storage
        .delete(&source.live_key(&kind.path("b")))
        .await
        .unwrap();

    let answer = coded(repo.copy_from("staging").await);

    assert_eq!(
        (answer, repo.stored().await),
        (refused(StatusCode::CONFLICT, "source_changed"), Vec::new())
    );
}

async fn a_copy_of_a_package_that_changes_in_the_source_changes_nothing(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    source
        .ctx
        .state
        .storage
        .put(&source.live_key(&kind.path("a")), &kind.body("a", "2.0"))
        .await
        .unwrap();

    let answer = coded(repo.copy_from("staging").await);

    assert_eq!(
        (answer, repo.stored().await),
        (refused(StatusCode::CONFLICT, "source_changed"), Vec::new())
    );
}

async fn a_repeated_copy_reads_a_changed_source_again(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a", "b"]).await;

    let changed = kind.body("a", "2.0");

    source
        .ctx
        .state
        .storage
        .put(&source.live_key(&kind.path("a")), &changed)
        .await
        .unwrap();

    let first = coded(repo.copy_from("staging").await);

    source.upload_body("a", &changed).await;

    let second = repo.copy_from("staging").await;

    assert_eq!(
        (
            first,
            second,
            repo.indexed().await,
            body_bytes(repo.get("a").await).await == changed
        ),
        (
            refused(StatusCode::CONFLICT, "source_changed"),
            copied(2, 0),
            kind.paths(&["a", "b"]),
            true
        )
    );
}

async fn a_repeated_copy_drops_what_left_the_source(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a", "c"]).await;

    repo.stopped_copy(&source, "a").await;

    repo.stage_by_hand(&source, &[kind.sidecar("c")]).await;

    for name in ["a", "c"] {
        source.call(Method::DELETE, &kind.path(name)).await;
    }

    source.upload("b").await;

    assert_eq!(
        (
            repo.copy_from("staging").await,
            repo.indexed().await,
            repo.internal().await
        ),
        (
            copied(1, 0),
            kind.paths(&["b"]),
            repo.marker_keys(ID, &["committed", "open", "published"])
        )
    );
}

async fn a_copy_with_an_id_that_is_open_for_uploads_is_409_and_changes_nothing(kind: Kind) {
    let repo = Repo::new(kind);

    repo.source(&["a"]).await;

    repo.staged(ID, &["b"]).await;

    let before = repo.stored_and_staged().await;

    let answer = coded(repo.copy_from("staging").await);

    assert_eq!(
        (answer, repo.stored_and_staged().await == before),
        (refused(StatusCode::CONFLICT, "open_for_uploads"), true)
    );
}

async fn a_copy_with_an_id_that_is_open_for_another_source_is_409_and_changes_nothing(kind: Kind) {
    let repo = Repo::new(kind);

    repo.sibling("nightly").upload("b").await;

    repo.stopped_copy(&repo.source(&["a"]).await, "a").await;

    let before = repo.stored_and_staged().await;

    let answer = coded(repo.copy_from("nightly").await);

    assert_eq!(
        (answer, repo.stored_and_staged().await == before),
        (
            refused(StatusCode::CONFLICT, "copy_of_another_source"),
            true
        )
    );
}

async fn an_id_that_is_open_for_a_copy_takes_no_open_upload_or_commit(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_copy(&repo.source(&["a"]).await, "a").await;

    let before = repo.stored_and_staged().await;

    let answers = [
        repo.open(ID).await,
        repo.stage(ID, "b").await,
        repo.commit(ID).await.0,
    ];

    assert_eq!(
        (answers, repo.stored_and_staged().await == before),
        ([StatusCode::CONFLICT; 3], true)
    );
}

async fn an_abort_removes_an_open_copy(kind: Kind) {
    let repo = Repo::new(kind);

    repo.stopped_copy(&repo.source(&["a"]).await, "a").await;

    assert_eq!(
        (repo.abort(ID).await, repo.stored_and_staged().await),
        (StatusCode::NO_CONTENT, Vec::new())
    );
}

async fn a_copy_of_an_unknown_or_an_empty_source_is_404_and_makes_no_state(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    source.call(Method::DELETE, &kind.path("a")).await;

    assert_eq!(
        (
            coded(repo.copy_from("staging").await),
            coded(repo.copy_from("unknown").await),
            repo.internal().await.len()
        ),
        (
            refused(StatusCode::NOT_FOUND, "no_such_repository"),
            refused(StatusCode::NOT_FOUND, "no_such_repository"),
            0
        )
    );
}

async fn a_copy_with_a_bad_source_or_a_bad_id_is_400(kind: Kind) {
    let repo = Repo::new(kind);

    repo.source(&["a"]).await;

    let mut answers = Vec::new();

    for headers in [
        vec![(COPY_SOURCE, "myrepo"), (HEADER, ID)],
        vec![(COPY_SOURCE, ""), (HEADER, ID)],
        vec![(COPY_SOURCE, "a/b"), (HEADER, ID)],
        vec![(COPY_SOURCE, "../deb"), (HEADER, ID)],
        vec![(COPY_SOURCE, ".nora-txn"), (HEADER, ID)],
        vec![(HEADER, ID)],
        vec![(COPY_SOURCE, "staging")],
        vec![(COPY_SOURCE, "staging"), (HEADER, "a..b")],
    ] {
        answers.push(repo.copy(headers).await.0);
    }

    assert_eq!(answers, [StatusCode::BAD_REQUEST; 8]);
}

async fn a_copy_from_or_to_a_proxied_repository_is_409(kind: Kind) {
    for name in ["myrepo", "my*", "staging", "stag*"] {
        let repo = proxying(kind, name);

        assert_eq!(
            coded(repo.copy_from("staging").await),
            refused(StatusCode::CONFLICT, "proxied"),
            "{name}"
        );
    }
}

async fn a_copy_of_a_changed_source_is_refused_as_json(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.source(&["a"]).await;

    source
        .ctx
        .state
        .storage
        .delete(&source.live_key(&kind.path("a")))
        .await
        .unwrap();

    let headers = vec![(COPY_SOURCE, "staging"), (HEADER, ID)];

    assert_eq!(
        coded_json(repo.copy_call(headers).await).await,
        refused(StatusCode::CONFLICT, "source_changed")
    );
}

async fn a_copy_onto_other_bytes_is_refused_as_json(kind: Kind) {
    let repo = Repo::new(kind);

    repo.upload_body("a", &kind.body("a", "2.0")).await;

    repo.source(&["a"]).await;

    let headers = vec![(COPY_SOURCE, "staging"), (HEADER, ID)];

    assert_eq!(
        coded_json(repo.copy_call(headers).await).await,
        refused(StatusCode::CONFLICT, "published_with_other_bytes")
    );
}

async fn each_transaction_call_is_refused_as_json(kind: Kind) {
    let repo = Repo::new(kind);

    let transaction = format!("-/transactions/{ID}");

    let body = kind.body("a", "1.0");

    let not_open = repo.stage_call(ID, "a", &body).await;

    repo.upload("a").await;

    repo.open(ID).await;

    let published = repo.stage_call(ID, "a", &body).await;

    repo.commit(ID).await;

    let committed = repo.stage_call(ID, "a", &body).await;

    let aborted = repo.call(Method::DELETE, &transaction).await;

    repo.mark(ID, TransactionState::Expired { at: now_unix() })
        .await;

    let expired = repo.call(Method::POST, &transaction).await;

    let proxied = proxying(kind, "myrepo")
        .call(Method::POST, &transaction)
        .await;

    let expected = [
        (not_open, StatusCode::NOT_FOUND, "not_open"),
        (published, StatusCode::CONFLICT, "package_published"),
        (committed, StatusCode::GONE, "committed"),
        (aborted, StatusCode::CONFLICT, "committed"),
        (expired, StatusCode::GONE, "expired"),
        (proxied, StatusCode::CONFLICT, "proxied"),
    ];

    for (response, status, error) in expected {
        assert_eq!(coded_json(response).await, refused(status, error));
    }
}

async fn an_upload_to_a_proxied_repository_has_a_code_only_in_a_transaction(kind: Kind) {
    let repo = proxying(kind, "myrepo");

    let body = kind.body("a", "1.0");

    let staged = repo.stage_call(ID, "a", &body).await;

    assert_eq!(
        coded_json(staged).await,
        refused(StatusCode::CONFLICT, "proxied")
    );

    let plain = send(&repo.ctx.app, Method::PUT, &repo.uri(&kind.path("a")), body).await;

    assert_eq!(plain.status(), StatusCode::CONFLICT);

    assert_eq!(
        body_bytes(plain).await,
        "Repository is a pull-through proxy (read-only)"
    );
}

async fn a_copy_with_an_expired_id_is_410(kind: Kind) {
    let repo = Repo::new(kind);

    repo.source(&["a"]).await;

    repo.mark(ID, TransactionState::Expired { at: now_unix() })
        .await;

    assert_eq!(
        coded(repo.copy_from("staging").await),
        refused(StatusCode::GONE, "expired")
    );
}

async fn a_copy_with_an_id_that_uploads_committed_is_410(kind: Kind) {
    let repo = Repo::new(kind);

    repo.source(&["a"]).await;

    repo.staged(ID, &["b"]).await;

    repo.commit(ID).await;

    assert_eq!(
        coded(repo.copy_from("staging").await),
        refused(StatusCode::GONE, "committed")
    );
}

async fn a_copy_with_the_id_of_a_copy_of_another_source_is_409_and_changes_nothing(kind: Kind) {
    let repo = Repo::new(kind);

    repo.source(&["a"]).await;

    repo.sibling("nightly").upload("b").await;

    let first = repo.copy_from("staging").await;

    let before = (repo.stored().await, repo.internal().await);

    let other = coded(repo.copy_from("nightly").await);

    let unchanged = (repo.stored().await, repo.internal().await) == before;

    assert_eq!(
        (other, unchanged, repo.copy_from("staging").await == first),
        (
            refused(StatusCode::CONFLICT, "copy_of_another_source"),
            true,
            true
        )
    );
}

async fn a_copy_of_a_package_name_that_an_object_store_encodes_is_published(kind: Kind) {
    let repo = Repo::on(kind, create_test_context_in_memory(|_| {}));

    repo.source(&["a-1.0~rc1"]).await;

    repo.copy_from("staging").await;

    assert_eq!(repo.indexed().await, kind.paths(&["a-1.0~rc1"]));
}

async fn a_copy_writes_one_audit_entry(kind: Kind) {
    let repo = Repo::on(
        kind,
        create_test_context_with_config(|config| config.audit.mode = AuditMode::File),
    );

    repo.source(&["a", "b"]).await;

    repo.copy_from("staging").await;

    repo.copy_from("staging").await;

    let audit = &repo.ctx.state.audit;

    audit.shutdown().await;

    let entries: Vec<_> = std::fs::read_to_string(audit.path())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|entry| entry["action"] != "push")
        .map(|entry| ["action", "artifact", "detail"].map(|field| entry[field].clone()))
        .collect();

    assert_eq!(
        entries,
        [["copy", "myrepo/build-42", "staging: 2 copied, 0 present"]]
    );
}

async fn a_copy_completes_a_stopped_commit_of_the_source(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.sibling("staging");

    source.stopped_commit(ID, &["a", "b"]).await;

    source
        .copy_staged_to_live(&[kind.sidecar("a"), kind.staged("a")])
        .await;

    let answer = repo.copy_from("staging").await;

    assert_eq!(
        (
            answer,
            [repo.indexed().await, source.indexed().await],
            source.get("b").await.status(),
            repo.internal().await
        ),
        (
            copied(2, 0),
            [(); 2].map(|()| kind.paths(&["a", "b"])),
            StatusCode::OK,
            [
                repo.marker_keys(ID, &["committed", "open", "published"]),
                source.marker_keys(ID, &["committed", "open"])
            ]
            .concat()
        )
    );
}

async fn a_copy_that_cannot_complete_the_source_or_the_target_is_500_and_stages_nothing(
    kind: Kind,
) {
    let dir = tempfile::tempdir().unwrap();

    let (storage, probe) = mutation_probe(dir.path().to_str().unwrap());

    let repo = Repo::on(kind, create_test_context_with_storage(storage));

    let source = repo.source(&["a"]).await;

    probe.forget_mutations().await;

    let mut answers = Vec::new();

    for unlisted in [&source, &repo] {
        let transactions = format!("{PREFIX}{}/{}/", kind.registry(), unlisted.name);

        probe.fail_listings_of(&transactions).await;

        answers.push(repo.copy_from("staging").await.0);

        probe.heal().await;
    }

    assert_eq!(
        (answers, probe.mutations().await),
        (vec![StatusCode::INTERNAL_SERVER_ERROR; 2], Vec::new())
    );
}

async fn a_write_to_the_source_waits_for_the_copy(kind: Kind) {
    let repo = Repo::new(kind);

    let source = repo.sibling("early");

    source.upload("a").await;

    let before = source.stored().await;

    let (source_lock, target_lock) = (source.publish_lock(), repo.publish_lock());

    let target_guard = target_lock.lock().await;

    let path = kind.path("a");

    let waiting = async {
        wait_for_calls(&source_lock, 3).await;

        let unchanged = source.stored().await == before;

        drop(target_guard);

        unchanged
    };

    let (copy, deleted, uploaded, unchanged) = in_time(async {
        tokio::join!(
            repo.copy_from("early"),
            source.call(Method::DELETE, &path),
            source.upload("b"),
            waiting
        )
    })
    .await;

    assert_eq!(
        (
            unchanged,
            copy,
            repo.indexed().await,
            [deleted.status(), uploaded],
            source.indexed().await
        ),
        (
            true,
            copied(1, 0),
            kind.paths(&["a"]),
            [StatusCode::NO_CONTENT, StatusCode::CREATED],
            kind.paths(&["b"])
        )
    );
}

async fn two_copies_in_opposite_directions_both_end(kind: Kind) {
    let repo = Repo::new(kind);

    let other = repo.source(&["b"]).await;

    repo.upload("a").await;

    let locks = [repo.publish_lock(), other.publish_lock()];

    let guards = [locks[0].lock().await, locks[1].lock().await];

    let release = async {
        for lock in &locks {
            wait_for_calls(lock, 2).await;
        }

        drop(guards);
    };

    let (to_other, from_other, ()) = in_time(async {
        tokio::join!(
            other.copy(vec![(COPY_SOURCE, "myrepo"), (HEADER, "build-1")]),
            repo.copy(vec![(COPY_SOURCE, "staging"), (HEADER, "build-2")]),
            release
        )
    })
    .await;

    assert_eq!(
        (
            to_other,
            from_other,
            [repo.indexed().await, other.indexed().await]
        ),
        (
            copied(1, 0),
            copied(1, 1),
            [(); 2].map(|()| kind.paths(&["a", "b"]))
        )
    );
}

#[tokio::test]
async fn each_coded_refusal_has_its_status_and_code() {
    let table = [
        (CodedRefusal::NotOpen, 404, "not_open"),
        (CodedRefusal::NoSuchRepository, 404, "no_such_repository"),
        (CodedRefusal::SourceChanged, 409, "source_changed"),
        (
            CodedRefusal::PublishedWithOtherBytes,
            409,
            "published_with_other_bytes",
        ),
        (CodedRefusal::PackagePublished, 409, "package_published"),
        (CodedRefusal::OpenForUploads, 409, "open_for_uploads"),
        (CodedRefusal::OpenForCopy, 409, "open_for_copy"),
        (
            CodedRefusal::CopyOfAnotherSource,
            409,
            "copy_of_another_source",
        ),
        (CodedRefusal::Proxied, 409, "proxied"),
        (CodedRefusal::AbortOfCommitted, 409, "committed"),
        (CodedRefusal::Committed, 410, "committed"),
        (CodedRefusal::Expired, 410, "expired"),
    ];

    for (refusal, status, error) in table {
        assert_eq!(
            coded_json(refusal.into_response()).await,
            refused(StatusCode::from_u16(status).unwrap(), error)
        );
    }
}

#[tokio::test]
async fn a_copied_rpm_record_has_the_time_of_the_copy_and_the_source_keeps_its_own() {
    let repo = Repo::new(Kind::Rpm);

    let source = repo.source(&["a"]).await;

    let mut old = source.record("a").await;

    old["file_time"] = 1.into();

    let (_, sidecar) = Kind::Rpm.sidecar("a");

    source
        .ctx
        .state
        .storage
        .put(
            &source.live_key(&sidecar),
            &serde_json::to_vec(&old).unwrap(),
        )
        .await
        .unwrap();

    let start = cache_ttl::now_unix();

    repo.copy_from("staging").await;

    let copied = repo.record("a").await["file_time"].as_u64().unwrap();

    assert_eq!((source.record("a").await, copied >= start), (old, true));
}

#[tokio::test]
async fn a_copy_keeps_each_distribution_of_a_deb_repository() {
    let repo = Repo::new(Kind::Deb);

    let source = repo.sibling("staging");

    for (distribution, component) in [("bookworm", "main"), ("trixie", "extra")] {
        send(
            &repo.ctx.app,
            Method::PUT,
            &source.uri(&format!(
                "pool/{distribution}.deb?distribution={distribution}&component={component}"
            )),
            Kind::Deb.body("a", "1.0"),
        )
        .await;
    }

    repo.copy_from("staging").await;

    let mut indexed = Vec::new();

    for layout in ["bookworm/main", "trixie/extra"] {
        let index = format!("dists/{layout}/binary-amd64/Packages");

        indexed.extend(filenames(&repo.text(&index).await));
    }

    assert_eq!(indexed, ["pool/bookworm.deb", "pool/trixie.deb"]);
}
