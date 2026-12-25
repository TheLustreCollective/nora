use std::{fs::File, io::Read, path::PathBuf, time::UNIX_EPOCH};

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    Extension,
};

use super::{
    abort, commit, maintain, now_unix, open, HostedRegistry, TransactionId, TransactionState,
    HEADER, OPEN_SECS, PREFIX, REMEMBERED_SECS,
};
use crate::{
    auth::NamespaceAuthority,
    backup::{create_backup, restore_backup},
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
    ctx: TestContext,
}

impl Repo {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            ctx: create_test_context(),
        }
    }

    fn uri(&self, path: &str) -> String {
        format!("/{}/myrepo/{path}", self.kind.registry())
    }

    fn live_key(&self, path: &str) -> String {
        format!("{}/myrepo/{path}", self.kind.registry())
    }

    fn transaction_key(&self, id: &str, file: &str) -> String {
        format!("{PREFIX}{}/myrepo/{id}/{file}", self.kind.registry())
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
        send_with_headers(
            &self.ctx.app,
            Method::PUT,
            &self.uri(&self.kind.path(name)),
            vec![(HEADER, id)],
            body.to_vec(),
        )
        .await
        .status()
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
        send(
            &self.ctx.app,
            Method::PUT,
            &self.uri(&self.kind.path(name)),
            self.kind.body(name, "1.0"),
        )
        .await
        .status()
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
        packages,
    }
}

async fn out_of_scope<R: HostedRegistry>(state: &AppState) -> [StatusCode; 3] {
    let state = || State(state.clone());

    let path = || Path(("otherrepo".to_string(), ID.to_string()));

    let authority = || {
        Extension(NamespaceAuthority::from_oidc_scope(
            "ci",
            &["myrepo".to_string()],
            ScopeEnforcement::Enforce,
        ))
    };

    [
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

    assert_eq!(repo.commit(ID).await.0, StatusCode::NOT_FOUND);
}

async fn a_commit_with_no_package_answers_zero(kind: Kind) {
    let repo = Repo::new(kind);

    repo.open(ID).await;

    assert_eq!(repo.commit(ID).await.1, r#"{"packages":0}"#);
}

async fn a_commit_of_many_packages_rebuilds_the_index_one_time(kind: Kind) {
    let dir = tempfile::tempdir().unwrap();

    let (storage, probe) = mutation_probe(dir.path().to_str().unwrap());

    let repo = Repo {
        kind,
        ctx: create_test_context_with_storage(storage),
    };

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

    let repo = Repo {
        kind,
        ctx: create_test_context_with_storage(storage),
    };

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
        TransactionState::Published { at: 0, packages: 1 },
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
    let repo = Repo {
        kind,
        ctx: create_test_context_in_memory(|_| {}),
    };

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
        let repo = Repo {
            kind,
            ctx: create_test_context_with_config(|config| kind.proxy(config, name)),
        };

        assert_eq!(repo.open(ID).await, StatusCode::CONFLICT, "{name}");
    }
}

async fn the_maintenance_leaves_the_transactions_of_a_proxied_repository(kind: Kind) {
    for name in PROXIED_NAMES {
        let mut repo = Repo {
            kind,
            ctx: create_test_context_in_memory(|_| {}),
        };

        repo.stopped_commit(ID, &["a"]).await;

        let before = repo.internal().await;

        repo.ctx =
            create_test_context_with_storage_and_config(repo.ctx.state.storage.clone(), |config| {
                kind.proxy(config, name)
            });

        maintain(&repo.ctx.state, now_unix()).await;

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

async fn the_namespace_scope_refuses_each_write_route(kind: Kind) {
    let repo = Repo::new(kind);

    let answers = match kind {
        Kind::Rpm => out_of_scope::<Rpm>(&repo.ctx.state).await,
        Kind::Deb => out_of_scope::<Deb>(&repo.ctx.state).await,
    };

    assert_eq!(answers, [StatusCode::FORBIDDEN; 3]);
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
