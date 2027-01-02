# NORA Registry Protocol Compatibility

This document describes which parts of each registry protocol are implemented in NORA.

**Legend:** Full = complete implementation, Partial = basic support with limitations, Stub = placeholder, — = not implemented

## Support matrix

Which formats NORA proxies and hosts, the upstream each proxies by default, and what to know about each. The sections below describe the protocol coverage per format.

| Format | Pull (proxy/cache) | Push/Publish | Default Upstream | Notes |
|--------|:---:|:---:|---|---|
| Docker Registry v2 | ✅ | ✅ | `registry-1.docker.io` | hosted + proxy; cache on when `docker.upstreams` non-empty (Docker Hub by default) |
| Maven | ✅ | ✅ | `repo1.maven.org/maven2` | hosted + proxy |
| npm | ✅ | ✅ | `registry.npmjs.org` | hosted + proxy |
| Cargo | ✅ | ✅ | `crates.io` (sparse index) | hosted + proxy (sparse index) |
| PyPI | ✅ | ✅ | `pypi.org/simple/` | hosted + proxy |
| Go Modules | ✅ | — | `proxy.golang.org` | proxy only (modules immutable, push not in protocol) |
| Raw files | ⚠️ | ✅ | — (none by default) | hosted; pull-through per path prefix via `[raw.proxies]` / `NORA_RAW_PROXIES` (off by default); conditional `PUT`/`GET` (ETag, `If-Match`, `If-None-Match`) on every backend; upload verification via `Repr-Digest` (RFC 9530) |
| RubyGems | ✅ | ❌ | `rubygems.org` | proxy only — `gem push` not implemented |
| Terraform | ✅ | — | `registry.terraform.io` | proxy only; client configuration notes in COMPAT.md |
| Ansible Galaxy | ✅ | ❌ | `galaxy.ansible.com` | proxy only — `ansible-galaxy collection publish` not implemented |
| NuGet | ✅ | ✅ | `api.nuget.org` | proxy; hosted ids by `nora import`, and by `dotnet nuget push` when `nuget.push` is on (off by default, needs auth) |
| Pub (Dart/Flutter) | ✅ | ❌ | `pub.dev` | proxy only — `dart pub publish` not implemented |
| CPAN | ✅ | — | `www.cpan.org` | proxy only |
| Composer (PHP) | ✅ | ✅ | `repo.packagist.org` | hosted + proxy; Composer 2 only; off by default (`NORA_COMPOSER_ENABLED=true`, included in `all`); `composer audit` forwarded to the upstream |
| Conan (C/C++) | ✅ | ❌ | `center2.conan.io` | proxy only (Conan 2 clients) |
| RPM (yum/dnf) | ⚠️ | ✅ | — (none by default) | hosted; pull-through via `[rpm.proxies]` / `NORA_RPM_PROXIES` (off by default); auto-generates `repodata/` |
| Debian/APT | ⚠️ | ✅ | — (none by default) | hosted; pull-through via `[deb.proxies]` / `NORA_DEB_PROXIES` (off by default); flat & structured layouts; auto-generates `Packages`/`Release`/`InRelease` |
| Hugging Face Hub | ✅ | — | `huggingface.co` | opt-in (`NORA_HF_ENABLED=true`, not in `all`); public models; files cached by digest, checked on the way in; never Xet; datasets not served — see COMPAT.md |

> **Helm charts** work via the Docker/OCI endpoint — `helm push`/`pull` with `--plain-http` or behind TLS reverse proxy.

> **Pull/Push legend:** ✅ supported · ⚠️ pull-through available but off by default (no default upstream) · ❌ not implemented · — not applicable (protocol has no push). Per-format details and cache strategy in [COMPAT.md](COMPAT.md).

## Docker (OCI Distribution Spec 1.1)

| Endpoint | Method | Status | Notes |
|----------|--------|--------|-------|
| `/v2/` | GET | Full | API version check |
| `/v2/_catalog` | GET | Full | List all repositories |
| `/v2/{name}/tags/list` | GET | Full | List image tags |
| `/v2/{name}/manifests/{ref}` | GET | Full | By tag or digest |
| `/v2/{name}/manifests/{ref}` | HEAD | Full | Check manifest exists |
| `/v2/{name}/manifests/{ref}` | PUT | Full | Push manifest |
| `/v2/{name}/manifests/{ref}` | DELETE | Full | Delete manifest |
| `/v2/{name}/blobs/{digest}` | GET | Full | Download layer/config |
| `/v2/{name}/blobs/{digest}` | HEAD | Full | Check blob exists |
| `/v2/{name}/blobs/{digest}` | DELETE | Full | Delete blob |
| `/v2/{name}/blobs/uploads/` | POST | Full | Start chunked upload |
| `/v2/{name}/blobs/uploads/{uuid}` | PATCH | Full | Upload chunk |
| `/v2/{name}/blobs/uploads/{uuid}` | PUT | Full | Complete upload |
| Namespaced `{ns}/{name}` | * | Full | Two-level paths |
| Deep paths `a/b/c/name` | * | — | Max 2-level (`org/image`) |
| Token auth (Bearer) | — | Full | WWW-Authenticate challenge |
| Token service `/api/docker/token` | GET, POST | Full | Under `docker_anon_pull`: the anonymous ping and every 401 on `/v2/` name it (Bearer). No credentials → a pull token; credentials as Basic or an OAuth2 `password` grant (containerd) → a token for that user and role; a wrong password → 401, so `docker login` checks it. Checked with docker 29, dockerd 27 as `registry-mirrors`, skopeo 1.4, podman 6.1 and containerd 1.7: login, push with credentials, anonymous pull, mirror pull. (#1226) |
| Cross-repo blob mount | POST | — | Not implemented |
| Referrers API | GET | — | OCI 1.1 referrers |

### Proxy cache and tag freshness

- Digest references (`sha256:…`) are content-addressed: cached forever, never
  revalidated.
- Tag references on **proxied** images are revalidated against the upstream on
  every pull by default (`docker.metadata_ttl = -1`). A positive
  `metadata_ttl` (seconds) is the staleness bound: within the window the
  cached tag is served without an upstream round trip; after it, the next pull
  revalidates. `0` or negative always revalidates.
- If every configured upstream fails and `docker.serve_stale = true`
  (default), the last cached manifest is served with `x-nora-stale: true`.
- Locally **pushed** (hosted) images are authoritative: a pushed tag is served
  as-is and never revalidated against an upstream. Pushing to a name that
  would otherwise proxy pins that tag to the pushed copy — to keep a tag
  tracking the upstream, do not push to it.

### Known Limitations
- Max 2-level image path: `org/image:tag` works, `org/sub/path/image:tag` returns 404
- Large monolithic blob PUT (>~500MB) may fail even with high body limit
- No cross-repository blob mounting
- Registry-mirror caching depends on Docker's image store / distribution client, not the storage driver. Docker applies the wrong credentials to mirror endpoints — it sends the upstream registry's credentials to the mirror (and on the containerd path clobbers per-mirror `hosts.toml` credentials), so an authenticated mirror pull fails and Docker falls back to the upstream, skipping the cache. Both the legacy and containerd code paths are affected ([moby/moby#30880](https://github.com/moby/moby/issues/30880), [#42022](https://github.com/moby/moby/issues/42022); upstream fix in progress in [#52532](https://github.com/moby/moby/pull/52532)). An unauthenticated mirror avoids it — set `[auth] docker_anon_pull = true` to serve pulls without a login while still requiring auth on push (this is the Docker-specific switch; the general `anonymous_read` does not open `/v2/`). For pull-through caching of non-Docker-Hub registries, the containerd image store additionally tags mirror requests with the `?ns=` upstream namespace ([containerd hosts.md](https://github.com/containerd/containerd/blob/main/docs/hosts.md)). (#578)

## npm

| Feature | Status | Notes |
|---------|--------|-------|
| Package metadata (GET) | Full | JSON with all versions |
| Scoped packages `@scope/name` | Full | URL-encoded path |
| Tarball download | Full | SHA256 verified |
| Tarball on another host (redirect) | Full | A tarball is fetched only for a version the upstream's packument lists (else 404, no tarball request). Redirects are followed to any http(s) host, at most 10 for the whole chain and within one `npm.proxy_timeout`; the upstream's credentials go only to its own origin, never past a hop that left it. An 11th redirect answers 502. Works with registries that serve tarballs from a storage host (GitHub Packages). |
| Scoped upstream (`npm.proxies` with a scope) | Full | Metadata is read from the upstream's own origin only: a packument redirect to another origin answers 502. |
| Tarball URL rewriting | Full | Points to NORA, not upstream |
| Store moved to another address | Partial | Tarball links follow the address that serves them, for a version whose tarball is in the store. A version whose tarball is not there stays out of the packument while the upstream is down, as no tarball can be fetched for it. |
| Publish (`npm publish`) | Full | Immutable versions |
| Unpublish | — | Immutable; use quarantine/blocklist to disable a version |
| Dist-tags (`latest`, `next`) | Partial | Read from metadata, no explicit management |
| Search (`/-/v1/search`) | — | Not implemented |
| Audit (`bulk` npm7 / `audits/quick` npm6) | Full | Proxy repos: forwarded to upstream verbatim; internal-namespace names stripped/refused; anonymous-read eligible. Proxied packages only (no local advisory DB). (#597) |
| Upstream proxy | Full | Configurable TTL |

## Maven

| Feature | Status | Notes |
|---------|--------|-------|
| Artifact download (GET) | Full | JAR, POM, checksums |
| Artifact upload (PUT) | Full | Any file type |
| GroupId path layout | Full | Dots → slashes |
| SHA1/MD5 checksums | Full | Stored alongside artifacts |
| `maven-metadata.xml` | Partial | Stored as-is, no auto-generation |
| SNAPSHOT versions | — | No SNAPSHOT resolution |
| Multi-proxy fallback | Full | Tries proxies in order |
| Deployed and proxied versions of one artifact | Full | A version deployed or imported here is served from here only; a file it lacks is `404` |
| Content-Type by extension | Full | .jar, .pom, .xml, .sha1, .md5 |

### Known Limitations
- `maven-metadata.xml` not auto-generated on publish (must be uploaded explicitly)
- No SNAPSHOT version management (`-SNAPSHOT` → latest timestamp)

## Cargo (Sparse Index, RFC 2789)

| Feature | Status | Notes |
|---------|--------|-------|
| `config.json` | Full | `dl` and `api` fields |
| Sparse index lookup | Full | Prefix rules (1/2/3/ab/cd) |
| Crate download | Full | `.crate` files by version |
| `cargo publish` | Full | Length-prefixed JSON + .crate |
| Dependency metadata | Full | `req`, `package` transforms |
| SHA256 verification | Full | On publish |
| Cache-Control headers | Full | `immutable` for downloads, `max-age=300` for index |
| Yank/unyank | — | Not implemented |
| Owner management | — | Not implemented |
| Categories/keywords | Partial | Stored but not searchable |

## PyPI (PEP 503/691)

| Feature | Status | Notes |
|---------|--------|-------|
| Simple index (HTML) | Full | PEP 503 |
| Simple index (JSON) | Full | PEP 691, via Accept header |
| Package versions page | Full | HTML + JSON |
| File download | Full | Wheel, sdist, egg |
| `twine upload` | Full | Multipart form-data |
| SHA256 hashes | Full | In metadata links |
| Case normalization | Full | `My-Package` → `my-package` |
| Upstream proxy | Full | Configurable TTL |
| JSON API metadata | Full | `application/vnd.pypi.simple.v1+json` |
| Yanking | — | Not implemented |
| Upload signatures (PGP) | — | Not implemented |

## Go Module Proxy (GOPROXY)

| Feature | Status | Notes |
|---------|--------|-------|
| `/@v/list` | Full | List known versions |
| `/@v/{version}.info` | Full | Version metadata JSON |
| `/@v/{version}.mod` | Full | go.mod file |
| `/@v/{version}.zip` | Full | Module zip archive |
| `/@latest` | Full | Latest version info |
| Module path escaping | Full | `!x` → `X` per spec |
| Immutability | Full | .info, .mod, .zip immutable after first write |
| Size limit for .zip | Full | Configurable |
| `$GONOSUMDB` / `$GONOSUMCHECK` | — | Not relevant (client-side) |
| Upstream proxy | — | Direct storage only |

## Raw File Storage

| Feature | Status | Notes |
|---------|--------|-------|
| Upload (PUT) | Full | Any file type; body streams to disk (O(frame) memory), so upload size is bounded by `raw.max_file_size` alone — `server.body_limit_mb` does not apply |
| Download (GET) | Full | Content-Type by extension |
| Delete (DELETE) | Full | |
| Exists check (HEAD) | Full | Returns size + Content-Type |
| Max file size | Full | Configurable `raw.max_file_size` (default 100MB), enforced incrementally mid-stream |
| Conditional overwrite (`If-Match`) | Full | ETag-based, returns 200 on success |
| Create-only (`If-None-Match: *`) | Full | Returns 412 if resource exists |
| Directory listing | — | Not implemented |
| Immutability | Full | Default; re-upload returns 409 unless conditional headers used |
| Pull-through proxy | Full | Per path prefix via `[raw.proxies]` / `NORA_RAW_PROXIES`; off by default |

Pull-through: `[raw.proxies]` maps a path prefix to an upstream URL, in the form of
`[rpm.proxies]` (a URL, or a table with `url` and `auth`; `NORA_RAW_PROXIES=name=url|user:pass,…`).
A table can also set `revalidate = true`. It is a config-file key only: a prefix from
`NORA_RAW_PROXIES` has `revalidate = false`, and `revalidate` under `[rpm.proxies]` or
`[deb.proxies]` stops the start.

```toml
[raw.proxies]
hashicorp = "https://releases.hashicorp.com"
github = "https://github.com"
nightly = { url = "https://builds.example.com", revalidate = true }
```

`GET /raw/hashicorp/terraform/1.16.1/terraform_1.16.1_linux_amd64.zip` is fetched on a miss from
`https://releases.hashicorp.com/terraform/1.16.1/terraform_1.16.1_linux_amd64.zip`. The first
request gets the file as it comes from the upstream, while NORA writes it and then stores it with
its sha-256 pin and the `X-Nora-Meta-*` annotations of the upstream answer; that response has
those annotations and the `ETag` and `Last-Modified` of the upstream, because the hash is known
only at the end. Upstream annotations
that break the annotation rules are dropped with a warning, and the file is stored without them.
A path below the base URL's own path keeps that path; no query string is sent.

Without `revalidate` (the default), a stored file is immutable: each later `GET` and `HEAD` gets
the stored file (ETag, `If-None-Match`, `Range`, streamed pin check) and the upstream is not asked.
The path keeps the sha-256 of its first download in an internal record. When the stored copy is
deleted, the next request for the path downloads the file whole before it sends a byte: a file
whose sha-256 differs from the record (the upstream replaced it) is answered 502 with both hashes
and the clear step, logged as an error, and not stored. `DELETE` leaves the record.
`POST /api/v1/admin/raw/unpin?path=<prefix>/<path>` (admin token) removes the record only: 204,
404 when there is none, the path is not under a prefix or `raw.enabled = false`, 400 for an
invalid path. Backup and migrate carry the records.

With `revalidate = true`, each later request asks the upstream whether the file changed, with the
upstream's `ETag` (`If-None-Match`) or, without one, its `Last-Modified` (`If-Modified-Since`). On
`304` it gets the stored file; on `200` the new file is streamed as on a first request and
replaces the stored copy and its pin. Such a prefix keeps no sha-256 record: its files change by
declaration.

Measured with curl 7.88.1 and GNU Wget 1.21.3 against a fixture upstream on local storage (an
HTTP server that logs each request with its `Range` and conditional headers, and redirects a
release path to a second host name), `raw.max_file_size` 1 MiB, a prefix without `revalidate`,
before the first request streamed. With both clients:

- First `GET`: one upstream `GET`, no `Range` or conditional header; the client gets 200 and the
  upstream bytes. Second `GET`: 200 from storage, no upstream request.
- `HEAD` of a stored file: 200 with `Content-Length` and the sha-256 `ETag`, no upstream request.
- Resumed download (`curl -C -`, `wget -c`, 20000 bytes on disk) of a stored file: 206, the
  completed file is identical to the upstream file, no upstream request. Of a file not stored yet:
  one upstream `GET` without `Range` for the whole file, then 206 to the client.
- A 2 MiB file: one upstream `GET`, 413 to the client, nothing stored.
- A file the upstream answers 404: one upstream `GET`, 404 to the client, nothing stored.
- A release path that redirects to a second host name (`localhost` here, named in
  `server.upstream_inside_hosts`): one `GET` to the first host, one to the second; the client gets
  200 and the file, no `Location`. Without that entry the redirect is refused: 502, one upstream
  `GET`, nothing stored, a warning naming the refused host.

With curl 7.88.1 and `github = "https://github.com"`, a GitHub release asset
(`/raw/github/BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-x86_64-unknown-linux-musl.tar.gz.sha256`,
which GitHub redirects to its asset host): 200 with the 114-byte file and its sha-256 `ETag`; the
second `GET` is the same file from storage.

- A prefix is the first path segment after `/raw/`: not empty, ASCII, without `/`, not starting
  with `.`, and not `-`. Any other key stops the start.
- With `revalidate = true`, a stored file is checked once on each read, with no retry. An upstream
  `404` or `410` removes a downloaded copy and answers 404; a file uploaded before the prefix
  became a proxy answers 404 and is kept, for `GET` and `HEAD`. Each other failure (unreachable,
  timeout, 5xx, 401, 403, any other 4xx, 429, an open circuit breaker) serves the stored copy with
  `x-nora-stale: true`. A changed file that declares a length above `raw.max_file_size` is 413,
  and the stored copy stays. An upstream that sends neither `ETag` nor `Last-Modified` gets a plain
  `GET`, so the file is downloaded again on each read.
- The upstream validators of each downloaded file are kept under `.nora-validators/`, outside
  `raw/`; backup and migrate carry them. So a client that got the start of a file with the upstream
  `ETag` resumes after the store: `If-Range` with that `ETag`, when it is strong, gets its range of
  the stored file, as `If-Range` with the sha-256 `ETag` does; another `If-Range` gets the whole file
  with 200. Without `revalidate` they serve only this: the upstream is not asked. The record names
  the sha-256 of the file it was written for, and the upstream `ETag` counts only while the stored
  file has that sha-256: after another file took its place (an upload while the path was under no
  prefix, a restore), the answer is 200 with the whole file. The same holds for a record with no
  sha-256, which an older build wrote under a `revalidate = true` prefix, until the file is
  downloaded again.
- Redirects are followed (GitHub release assets redirect to another host); the client gets the
  file, never the `Location`. As for every upstream, a hop to an inside address that the
  operator did not name is refused with 502 (#1379), for each read, and no stored copy is served.
- An open-ended `Range` (`bytes=N-`) of a file that is being downloaded gets 206 from the bytes as
  they come, when the upstream declared a length and `If-Range` is absent or names its strong
  `ETag`; another `If-Range` gets the whole file with 200, and a start at or past the end gets 416.
  Each other range form, and a file with no declared length, waits for the whole download, then gets
  its range of the stored file. For these, with `revalidate = true`, for a stored file that changed, a download that breaks
  off gives the range of the stored copy with `x-nora-stale: true`.
- A client that goes away does not stop a streamed download: the file is stored, and the next
  request gets the stored file.
- `raw.max_file_size` applies: an upstream file that declares a larger length is answered 413. A
  body with no declared length is stopped when it passes the limit: a streamed response fails, a
  whole download is answered 413. In both cases nothing is stored.
- `raw.proxy_timeout` (seconds, default 120, `NORA_RAW_PROXY_TIMEOUT`) bounds the whole download
  of a file: the first request and its retry, the body, and each continued part with the pauses
  before it. A download that passes it is not continued: it fails its response and stores nothing,
  and the next request starts at the first byte. A large file from a slow upstream needs a larger
  value. It bounds a `HEAD` to the upstream with its retry in the same way. `0` is refused at
  startup.
- `raw.proxy_idle_timeout` (seconds, default 30 or `raw.proxy_timeout`, whichever is smaller,
  `NORA_RAW_PROXY_IDLE_TIMEOUT`) bounds the time between two parts of a body. An upstream that
  keeps the connection open and sends no byte for that long is cut, and the download goes on or
  fails as one that breaks off (next point). An upstream that is slow but sends some bytes in each
  such time is not cut. The wait for the headers of an answer does not count. `0` and a value above
  `raw.proxy_timeout` are refused at startup. With 120 or more, a silent download is cut but not
  continued: the 120 s of the next point have passed.
- A download that breaks off mid-body goes on from its last byte when the first answer had a strong
  `ETag` and a declared length: NORA asks for `Range: bytes=N-` after 1 s, 2 s, 4 s, up to 30 s, and
  takes only a `206` with the same `ETag` and length. A network error, a timeout, 5xx, 429 or an open
  circuit breaker is asked again until no new byte came for 120 s or `raw.proxy_timeout` passed,
  whichever is first; a continued part that is silent when the 120 s end is cut at its idle limit.
  With each other answer, or without such an `ETag` and length, the download
  fails its response, stores nothing, and the next request downloads again.
- `raw.revalidate_timeout` (seconds, default 5, `NORA_RAW_REVALIDATE_TIMEOUT`, never longer than
  `raw.proxy_timeout`) bounds the time a check of a stored file of a `revalidate = true` prefix
  (`GET` or `HEAD`) waits for the upstream headers; when they have not come by then, the check
  failed and the stored copy is served. The body of a changed file keeps `raw.proxy_timeout`. `0`
  is refused at startup.
- For a file not stored, an upstream 4xx is 404; an upstream failure is 502, 503 while the prefix's
  circuit breaker is open (each prefix has its own), 429 with `Retry-After` when the upstream
  rate-limits.
- `PUT` under a prefix answers 409. `DELETE` removes the stored copy and its validators, so the next
  `GET` fetches the file again; `DELETE` of a file not stored is 404.
- `HEAD` of a file not stored sends `HEAD` to the upstream and answers with its `Content-Length`,
  `ETag`, `Last-Modified` and `X-Nora-Meta-*` annotations; nothing is stored and no download starts. A
  declared length above `raw.max_file_size` is 413. `HEAD` of a stored file answers from storage without `revalidate`.
  With `revalidate = true` it sends `HEAD` to the upstream on the same validators: `304` answers
  from the stored file, a failure from the stored file with `x-nora-stale: true`; `200` answers
  with the upstream's `Content-Length`, validators and annotations, and stores nothing; `404` or
  `410` removes the stored copy and answers 404.
- The curation blocklist applies before the upstream is asked. A path in an internal namespace is
  served from storage only and never asked of the upstream.
- Retention does not touch a key under a prefix: a `raw` rule removes hosted versions only, in
  `retention-plan`, `retention-apply` and the scheduled run.
- No digest quarantine: `curation.quarantine` does not hold raw files.
- A global `curation.min_release_age` is refused at startup while `[raw.proxies]` is set, even with
  a quarantine: an upstream file has no publish date NORA reads.
- Parallel requests for one file share one upstream request (the check of a stored file, or the
  download) while `server.proxy_coalesce` is on (the default): a request that comes during a
  streamed download gets the same bytes as they come, and the requests that wait on a check or a
  whole download get its answer. When the download is refused (413, 502, a differing sha-256, …),
  each request that waited gets the same status and text and asks no upstream itself; one that
  waited past its budget downloads on its own. A request that joined a streamed download that
  failed opens a new one. With `server.proxy_coalesce = false` each request asks the upstream on
  its own and downloads its own copy, and the last copy stored is kept; without `revalidate`, only
  a copy with the recorded sha-256 is stored.

## RubyGems

Caching proxy for rubygems.org. Immutable gem/gemspec caching with TTL-based index refresh.

| Feature | Status | Notes |
|---------|--------|-------|
| Compact index (`/info/{name}`) | Full | TTL-cached |
| Gem download (`/gems/{name}-{ver}.gem`) | Full | Immutable cache |
| Gemspec (`/quick/Marshal.4.8/...`) | Full | Immutable cache |
| Full index (`specs.4.8.gz`) | Full | TTL-cached |
| Latest index (`latest_specs.4.8.gz`) | Full | TTL-cached |
| Gem push | — | Proxy-only (read) |

Client: `bundle config mirror.https://rubygems.org http://nora:4000/gems/`

## Terraform

Caching proxy for registry.terraform.io. Provider binaries are immutably cached; metadata uses TTL.
NORA serves both Terraform protocols against the same upstream: the **Registry Protocol**
(origin-registry, service-discovery based) and the **Network Mirror Protocol** (what
`network_mirror` speaks).

| Feature | Status | Notes |
|---------|--------|-------|
| Service discovery (`.well-known/terraform.json`) | Full | Registry protocol; points to NORA |
| Provider versions list | Full | TTL-cached |
| Provider download metadata | Full | `download_url` rewritten to NORA |
| Provider binary download | Full | Immutable cache. Fetched from where the upstream's download metadata says, also when that metadata is not stored yet (cold cache, another replica): checked with terraform 1.16.5 for providers on GitHub releases (#1150) |
| Module versions list | Full | TTL-cached |
| Module download | Full | `X-Terraform-Get` header pass-through; an archive source asked for before its address is stored is resolved from the upstream again (#1150) |
| **Network mirror — `index.json`** | Full | Mirror protocol; list versions (#801) |
| **Network mirror — `{version}.json`** | Full | Mirror protocol; archives via NORA + `zh:` hash (#801) |
| Provider publish | — | Proxy-only (read) |

**When the upstream does not answer** (#1230): metadata whose stored copy is past `metadata_ttl`
is asked of the upstream once, for at most `revalidate_timeout`. When the upstream has not answered
by then, has failed, or its circuit breaker is open, the stored copy is served with
`X-Nora-Stale: true` and `Cache-Control: public, max-age=0, must-revalidate`, logged as a warning
and counted in `nora_proxy_stale_served_total`. With `trust_upstream_dates` on, the release-date
query to registry.terraform.io shares the same time with the revalidation. A stored copy that is not
JSON is no fallback: it is never served. Terraform waits 10 s for each network mirror request
(measured with Terraform 1.9.8), so the 5 s default keeps `terraform init` working on a warm cache
while the upstream is down. Metadata with no stored copy waits the full `proxy_timeout`, is asked
twice, and then answers 502 (503 with `Retry-After` while the breaker is open). A stored provider
archive is served without asking the upstream.

| Setting | Env | Default | Meaning |
|---------|-----|---------|---------|
| `proxy_timeout` | `NORA_TF_PROXY_TIMEOUT` | `30` | Seconds per upstream metadata request with no stored copy |
| `metadata_ttl` | `NORA_TF_METADATA_TTL` | `300` | Seconds a stored copy is served without asking the upstream |
| `serve_stale` | `NORA_TF_SERVE_STALE` | `true` | Serve the stored copy when the upstream fails |
| `revalidate_timeout` | `NORA_TF_REVALIDATE_TIMEOUT` | `5` | Seconds to wait for the upstream when a stored copy is there to serve (`proxy_timeout`, if lower); must not be 0 |

Client (network mirror — Terraform requires an `https:` URL, trailing slash):
`provider_installation { network_mirror { url = "https://nora.example.com/terraform/" } }`

**Limitations (accepted):**
- **Single upstream** — the `{hostname}` in a mirror request is validated but not routed;
  only the configured `terraform.proxy` upstream's providers resolve.
- **Mirror-mode integrity is weaker than registry mode** — in `network_mirror` mode
  Terraform does not run the origin-registry GPG check, and NORA does not itself verify
  `SHA256SUMS.sig`. Archives carry `zh:<sha256>` from upstream metadata (fail-closed: a
  platform without a resolvable shasum is omitted). Upgrade path: verify `SHA256SUMS.sig`
  against a pinned HashiCorp key at ingest.

## Ansible Galaxy (v3 API)

Caching proxy for galaxy.ansible.com. Collection tarballs are immutably cached.

| Feature | Status | Notes |
|---------|--------|-------|
| API discovery | Full | `/ansible/` and `/ansible/api/` |
| Collection list | Full | Short v3 and Pulp-style paths |
| Collection detail | Full | URL rewriting |
| Collection versions | Full | Paginated |
| Version detail | Full | Curation checks |
| Tarball download | Full | Immutable cache, both `/download/` and `/artifacts/` paths |
| Tarball curation | Full | Blocklist/allowlist, integrity verification |
| Collection publish | — | Proxy-only (read) |

Namespace and collection name validation follows Galaxy spec (`[a-z0-9_]+`).

Client: `ansible-galaxy collection install ns.name -s http://nora:4000/ansible/`

## NuGet (v3 API)

Caching proxy for api.nuget.org. Service index URLs are rewritten to point through NORA.

| Feature | Status | Notes |
|---------|--------|-------|
| Service index (`/v3/index.json`) | Full | `@id` URLs rewritten to NORA |
| Registration index | Full | TTL-cached. Advertised as `RegistrationsBaseUrl/3.6.0`, the gzip-compressed registration resource, so every answer is gzip-encoded (`Content-Encoding: gzip`), also to `Accept-Encoding: identity` — as api.nuget.org answers its `registration5-gz-semver2` (#1390). NuGet clients read it; a plain HTTP client needs `curl --compressed` or another gzip-aware reader |
| Version list (flat container) | Full | TTL-cached |
| `.nupkg` download | Full | Immutable cache. An upstream `429` for a package NORA holds no copy of is answered `429` with `Retry-After` — what is left of the upstream's window — and the upstream is not asked again until then, the registration read for a release date included; `dotnet restore` (SDK 8.0, 9.0) retries a `429`, while a `404` fails it at once. `nuget.upstream_429_retryable = false` (`NORA_NUGET_UPSTREAM_429_RETRYABLE`) answers `404`, as 1.4.14 did (#1325) |
| `.nuspec` download | Full | Immutable cache |
| Package push (`dotnet nuget push`) | Partial | Off by default (`NORA_NUGET_PUSH=true`); needs `auth.enabled` and a local or AWS S3 store. Only ids NORA hosts (`nuget.hosted_ids` or an import). The key of `-k` is an API token with a role that writes; Basic credentials from `nuget.config` work too. A new version 201, the same bytes again 200, other bytes under a pushed version 409; no key 401, a read-only token 403. Checked with dotnet SDK 6.0, 7.0, 8.0 and 9.0: push, `--skip-duplicate`, and restore of the pushed version as the same bytes (#1210). `dotnet nuget delete` and unlist are 405: a pushed version is not removed or replaced. nuget.exe not checked |
| Search (`/v3/query`) | Full | Proxied to the upstream, local results from the cache when it is unreachable. Listed as `SearchQueryService`, `/3.0.0-beta` and `/3.0.0-rc`; checked with `dotnet package search` (SDK 10.0.404) (#1215). No `packageType` filter (`/3.5.0` not listed) |
| Autocomplete (`/v3/autocomplete`) | Full | Listed as `SearchAutocompleteService`, `/3.0.0-beta` and `/3.0.0-rc` |

Client: `dotnet nuget add source http://nora:4000/nuget/v3/index.json -n nora`

## Pub (Dart/Flutter)

Caching proxy for pub.dev. Package archives are immutably cached with SHA256 verification.

| Feature | Status | Notes |
|---------|--------|-------|
| Package search (`/api/packages?q=`) | Full | Response URL rewriting |
| Package metadata (`/api/packages/{name}`) | Full | `archive_url` rewritten to NORA |
| Version metadata | Full | Cached |
| Security advisories | Full | Cached |
| Archive download (`.tar.gz`) | Full | Immutable cache, SHA256 verified |
| Package publish | — | Proxy-only (read) |

Client: `export PUB_HOSTED_URL=http://nora:4000/pub && dart pub get`

## Conan (C/C++)

Caching proxy for ConanCenter (center2.conan.io). Recipe and package files are immutably cached (scoped to revision hashes). Metadata uses TTL-based caching.

| Feature | Status | Notes |
|---------|--------|-------|
| Ping (`/v2/ping`) | Full | Returns `X-Conan-Server-Capabilities: revisions` |
| Recipe search | Full | Proxied to upstream |
| Recipe latest revision | Full | TTL-cached |
| Recipe revision list | Full | TTL-cached |
| Recipe file list | Full | Immutable cache (revision-scoped) |
| Recipe file download | Full | Immutable cache |
| Package latest revision | Full | TTL-cached |
| Package revision list | Full | TTL-cached |
| Package file list | Full | Immutable cache (revision-scoped) |
| Package file download | Full | Immutable cache |
| Recipe/package upload | — | Proxy-only (read) |
| Authentication | — | Anonymous read only |

Client: `conan remote add nora http://nora:4000/conan`

## RPM (yum/dnf)

Hosted repositories with server-generated repodata (createrepo-style). Each
`/rpm/{repo}/` path is an independent repository; publishing or deleting a
package regenerates `repodata/` (repomd.xml + sha256-named
primary/filelists/other.xml.gz). Package headers are parsed server-side — no
`createrepo_c` needed on the client.

Pull-through proxy repositories: map a repo name to one upstream yum repo
(`[rpm.proxies] fedora = "https://…/Everything/x86_64/os"`). A proxied repo is
read-only (writes → 409); upstream metadata (repodata/, including the
upstream's signatures) is served verbatim within `rpm.metadata_ttl` seconds
(default 300), packages are cached forever, and a stale cache is served with
`x-nora-stale: true` when the upstream is down or its circuit breaker is open. `nora mirror rpm --repo
<name>` pre-fetches every package for fully offline (air-gapped) clients.

A name in `[rpm.proxies]` can be a pattern, for upstream repos whose names are not known ahead:

```toml
[rpm.proxies]
"build-*" = "https://central.example/rpm/{repo}"
```

- `*` matches any run of characters of one repo name, also none. It is the only wildcard.
- `{repo}` in the URL is replaced by the repo name of the request. A pattern whose URL has no
  `{repo}` in the path, or has it in the host, is refused at start. The URL of an exact name is
  used as written.
- An exact name wins. Else the first pattern that matches wins, in the sorted order of the
  patterns.
- A pattern matches only a name of letters, digits and `- _ . + ~ :` with no `..`.
- Each name a pattern matches is a proxied repo, so it is read-only. NORA does not start (exit code
  78) when a pattern matches a stored repo that holds uploaded packages or a transaction that is open
  or whose commit stopped, and names the table, the pattern and the repos. Rename the pattern, or
  add an exact entry for each name that the proxy is to take over: an exact entry is not checked,
  the repo becomes read-only, and its stored files are served as the cache of the proxy. Commit or
  abort its transactions first: a proxied repo has none, so what is left of them stays in storage.
- For that check NORA lists the stored rpm or deb files and the transactions of that format once at
  start, only when the table has a pattern. When a listing fails, NORA does not start (exit code 1).
- All names of one pattern share one rate-limit window (an upstream `429`), and
  `nora mirror rpm --repo` takes a name that the pattern matches, not the pattern.

`NORA_RPM_PROXIES` takes the same names: `build-*=https://central.example/rpm/{repo}`.

| Feature | Status | Notes |
|---------|--------|-------|
| `repodata/repomd.xml` | Full | Regenerated on publish/delete, `Cache-Control: no-cache` |
| `primary.xml.gz` | Full | name/evr/arch (`src` for a source package: one with no SOURCERPM tag in its header), provides/requires/conflicts/obsoletes with flags, primary file subset, header-range |
| `filelists.xml.gz` | Full | All files with dir/ghost types |
| `other.xml.gz` | Full | Changelogs (last 10 per package, configurable) |
| Package publish (`PUT {repo}/{name}.rpm`) | Full | Header parsed and validated; invalid RPMs rejected |
| Package delete (`DELETE {repo}/{name}.rpm`) | Full | Repodata regenerated |
| Package download | Full | Byte-identical, sha256 pkgid in repodata |
| GPG-signed repodata (`repomd.xml.asc`) | Full | Signed on every regeneration; verify with `repo_gpgcheck=1`. Object-store backends (S3/GCS) require `signing.key_path` — without it signing is disabled with a startup warning. A provisioned key must be Ed25519 (since 1.4.2); any other algorithm is a fatal startup error |
| Public key (`repodata/repomd.xml.key`) | Full | Armored, for `gpgkey=`; key auto-generated at first boot |
| Package signatures (`gpgcheck=1`) | — | Packages are stored as uploaded; NORA signs metadata, not packages |
| Reconcile (`POST {repo}/-/reindex`) | Full | Heals out-of-band storage changes: drops orphan metadata, adopts added packages, rebuilds + re-signs repodata |
| Package transactions (`{repo}/-/transactions/{id}`) | Full | Hosted repos only: many packages, published together with one index rebuild. See below |
| Copy of a repo (`POST {repo}/-/copy`) | Full | Hosted repos only: all packages of another hosted rpm repo, copied on the server and published as one transaction. See below |
| Upstream proxy | Full | Per-repo pull-through via `[rpm.proxies]`; digest quarantine via `[curation.rpm]`. A package is never held in memory to read or serve it: a missing one is downloaded whole to a temp file, stored, then streamed from storage with its pin checked, and parallel requests for it share one download. A package above `rpm.max_file_size` is 413 and not stored; a package the store refuses to write is served from the downloaded file. If the temp file cannot be created, the package is streamed from the upstream and not stored, and the stream breaks off at `rpm.max_file_size`; with digest quarantine on, that request is 500. An upstream `429` for a file NORA holds no copy of is answered `429` with `Retry-After`, and that upstream is not asked again until then; a stale metadata copy is still served. While the circuit breaker is open, a stored index file past its TTL is served with `x-nora-stale: true` and the upstream is not asked. The window is each configured upstream's, so a rate limit on one repo's mirror does not answer for another repo; the circuit breaker stays one for the format. dnf (Fedora 41) makes its four attempts at once either way and names the status; NORA asks the upstream once for all of them (measured through NORA). `rpm.upstream_429_retryable = false` (`NORA_RPM_UPSTREAM_429_RETRYABLE`) answers `404`, as 1.4.14 did (#1325). When NORA asks the upstream for an index file or a package it holds no copy of, live or below a pin, the answer is `404` only when the upstream answers `404` or another `4xx`; an open circuit breaker is `503` with `Retry-After`, and any other failure is `502`: a `5xx`, a timeout, a connection error, a body that breaks off |
| Offline mirror | Full | `nora mirror rpm --repo <name> [--arch x86_64,noarch]` warms the full package set |
| Removal of an empty repo | Full | Hosted repos only, off by default: a retention rule with `remove_empty = true`. See below |
| Pinned repo state | Full | `/rpm/{repo}/@sha256:{digest}/` serves the repo as it was when NORA, or the NORA it proxies, served the `repomd.xml` with that sha256, for a proxied and a hosted repo. See below |
| sqlite metadata (`*_db`) | — | XML metadata only (all modern dnf/yum versions) |
| Delta RPMs (`prestodelta`) | — | Not generated |
| Module metadata (`modules.yaml`) | — | Not generated |

Pinned repo state. Each `repodata/repomd.xml` NORA serves to a `GET` is kept by its sha256,
and for a proxied repo a repodata file whose name starts with its own sha256 is read from the
store with no upstream request. A client that pins a repo state:

1. Gets `/rpm/{repo}/repodata/repomd.xml`. The answer names the pinned path in
   `Content-Location: /rpm/{repo}/@sha256:{digest}/repodata/repomd.xml` when NORA kept that
   copy (or computes the sha256 of the body itself). `HEAD` keeps no copy and names no pin.
2. Uses `baseurl=http://nora:4000/rpm/{repo}/@sha256:{digest}/`.

`GET /rpm/{repo}/@sha256:{digest}/repodata/repomd.xml`:

- `200`: the kept bytes, unchanged, with `Cache-Control: max-age=31536000, immutable`. Each
  file this index names is stored; for a proxied repo, a missing one was fetched from the
  upstream and stored first, and one that the index lists with a `sha256` checksum is stored
  only with these bytes. A file already kept is not read here: its bytes are checked when the
  file itself is read.
- `404`: NORA kept no `repomd.xml` with this sha256 and, for a proxied repo, the upstream has
  none (see below). For a hosted repo also: a file the index names is not stored.
- `500`: the kept copy does not match its sha256.
- `502` (proxied repo): the upstream answered the pinned path with other bytes, which are not
  stored, or a file the index names could not be fetched or stored (an upstream `404` too), or
  the upstream has it only with other bytes than the listed `sha256`. The
  files stored before the failure stay, so the next request goes on from there. Also `502`,
  with nothing fetched: the index is not one well-formed XML document with a `repomd` root, an
  element in it has an `xml:base`, one of its `<location>` elements has no `href` or names a
  package or a file outside `repodata/`, a `sha256` checksum in it is malformed, or it lists one
  file with two different `sha256`.

For a proxied repo of which NORA kept no copy, it asks the upstream at the same pinned path
(`{upstream}/@sha256:{digest}/repodata/repomd.xml`), keeps an answer whose sha256 is `{digest}`,
and goes on as with a copy it kept itself. So a NORA in front of another NORA serves a state that
only the other one holds. An upstream that is not a NORA answers `404` there, and so does NORA;
one that answers `200` with an error page gives `502`. Any other upstream failure is answered as
for each file NORA holds no copy of (see "Upstream proxy" above): `502`, or `503` with
`Retry-After` for an open circuit breaker.

For a proxied repo, a `repodata/` file that the pinned index lists with a `sha256` checksum is
served with the listed bytes, never others, and with
`Cache-Control: max-age=31536000, immutable`: from the copy NORA keeps by that sha256, else from
the stored current file when it still matches, else from the upstream at the same pinned path
(`{upstream}/@sha256:{digest}/…`), else from the upstream at the plain path. When a `GET` of the
current `repomd.xml` gives a state that NORA had not kept, NORA makes the copies of its listed
files with a fixed name, such as `repodata/primary.xml.gz`, in the background directly after the
answer. So a pin stays whole when the upstream replaces such a file later. A listed file whose name
starts with its own sha256 is not replaced in place, and the first read of the pin fetches it. When
no source has the listed bytes, the answer is `502`, nothing is stored, and the current file
stays as it is. A `repodata/` path under a pin whose index NORA does not have and cannot get has
the answer of that index (`404` or another failure), not the current file.

`GET /rpm/{repo}/@sha256:{digest}/repodata/repomd.xml.asc` is the detached signature of the kept
`repomd.xml`, for `repo_gpgcheck=1` with a pin, with `Cache-Control: max-age=31536000, immutable`.
`HEAD` does the same work and answers without the body.

- Hosted repo: each index rebuild with signing on writes the signature of the state it makes. NORA
  signs nothing at a request, and serves a kept signature also after signing is turned off. The
  answer is `404` for a state that was built with signing off, for a state that no client read, and
  for a state that an older NORA built: the next publish, delete or reindex with signing on makes a
  state with a signature.
- Proxied repo: NORA asks the upstream at the same pinned path, only when it has the kept
  `repomd.xml`, so a client gets that index first. It keeps an armored detached signature and serves
  it from the store after that. The answer is `404` when the upstream answers `404`, or `200` with
  a body that is no such signature: an upstream that is not a NORA has no such path. An upstream
  `429` is `429` with `Retry-After`, or `404` with `rpm.upstream_429_retryable = false`. Any other
  failure is `502`: another `4xx` such as `401` or `403`, a `5xx`, a timeout, a connection error. An
  open circuit breaker is `503` with `Retry-After`. Nothing is kept after a failure. NORA does not
  check the signature against a key; the client does.
- A pin keeps the signature of its time. After a new signing key, `repodata/repomd.xml.key` is the
  new key, so a client needs the old public key for an old pin.

Every other path under the pin is the answer of the same path without it: a package, a file the
index does not list, and a file it lists only with a checksum of another type.
`HEAD` of the pinned index reads or fetches the index as `GET` does, but not the files it names.
`HEAD` of a listed file answers from the store and does not fetch the file. Limits:

- A repodata file without a sha256 name that is listed only with a checksum of another type (such
  as `sha512`) resolves to the current copy.
- A package that was never pulled before the upstream removed it is `404`.
- A pin holds what NORA has stored. A file with a fixed name that the upstream replaced between the
  live answer and the end of its background copy is `502`. A copy that failed is not tried again by
  a later live read, only by the first read of the pin. The other files a pinned index names are
  fetched on the first request for it, so ask for the pinned index soon after NORA served it: a file
  the upstream has since removed and NORA never stored is `502`.
- Nothing is pruned: kept `repomd.xml` copies, their signatures, the copies of the files they list
  and old repodata files stay in storage (#1412). A signed hosted repo keeps one signature for each
  rebuild, also for a state that no client read.
  A rebuild of a hosted repo prunes no repodata file that a kept `repomd.xml` names.
- Hosted repo: a pin holds the index and the repodata files it names, not the packages. A
  package is the current one: a package deleted or replaced since is `404` or the new bytes.
- Hosted repo: a state is kept when a client reads its `repomd.xml` with `GET`. A state that
  nobody read has no pin. The first read of a state waits for a publish of the repo in progress.
- Hosted repo: a retention rule with `remove_empty = true` removes the pins and their signatures
  with the repo.
- An upload or a delete whose path starts with `@sha256:` is `400`.

Package transactions. Each upload rebuilds the index, so a client can read a repo that has only a
part of a build. With a transaction, the index names all packages of the build or none:

```bash
repo=http://nora:4000/rpm/myrepo
curl -f -u user:pass -X POST "$repo/-/transactions/build-42"
curl -f -u user:pass -H 'X-Nora-Transaction: build-42' -T a.rpm "$repo/a.rpm"
curl -f -u user:pass -H 'X-Nora-Transaction: build-42' -T b.rpm "$repo/b.rpm"
curl -f -u user:pass -X POST "$repo/-/transactions/build-42/commit"
```

- The client chooses the id: 1 to 64 characters from `A-Z`, `a-z`, `0-9`, `.`, `_` and `-`, with no
  `.` first and no `..`. An id belongs to one repo, and it is for uploads or for one copy (see
  below).
- Before the commit, no index and no download has the packages. A `HEAD` of a package path with the
  header `X-Nora-Transaction` is `200` when the package is in that transaction or published.
- The commit answers `{"packages": 2}`. A repeated commit gets the same answer, so a client can
  retry it. When the server stops during a commit, the next upload, delete or reindex of the repo,
  a repeated commit or the hourly maintenance completes it.
- An upload in a transaction to a path that is already published is `409`. When two transactions
  have the same path, the first commit wins and the second leaves that package as it is. An upload
  with no header replaces a package, as before.
- An upload with an id that is not open is `404`; with an id that is committed or expired it is
  `410`.
- `DELETE {repo}/-/transactions/{id}` removes an open transaction. A committed one is `409`.
- A transaction with no open and no upload for 24 hours expires, and its packages are removed. NORA
  remembers a committed or expired id for 30 days; after that the id is free.
- The packages of a transaction use storage below `.nora-txn/`; backup carries them. Reindex and
  retention do not see them.
- During a commit, a client that knows the path of a package can get it before the index names it.
  In a deb repo each distribution has its own index, and the indexes change one after the other.
- An index rebuild of a deb repo writes `InRelease` last, and that one write shows the new state to
  apt. `Release` and `Release.gpg` are two writes: a client that reads this detached pair during a
  rebuild can get a signature that does not match, and its retry succeeds.
- A repo in `[rpm.proxies]` or `[deb.proxies]` has no transactions: `409`.
- Paths below `-/` are reserved: an upload or a delete of a package there is `400`.

Copy of a repo. A client that tested a build in one repo can publish the same packages in another
one with no second upload:

```bash
curl -f -u user:pass -X POST -H 'X-Nora-Copy-Source: staging' -H 'X-Nora-Transaction: build-42' \
  http://nora:4000/rpm/release/-/copy
```

- The call copies each package that the metadata of `staging` names to the same path in `release`,
  and publishes them as the transaction `build-42` of `release`, with one index rebuild. The source
  is a hosted repo of the same format on the same server, and the copy does not change its packages
  or its index.
- The answer is `{"packages": 2, "present": 1}`: two packages copied, and one that `release` had
  with the same sha256.
- A package that `release` has at the same path with other bytes makes the call `409`. The
  transaction is removed, and nothing is copied.
- One id is for uploads or for one copy. A copy with an id that is open for uploads, or that is of a
  copy of another source, is `409`. An open, an upload or a commit with an id that is open for a copy
  is `409`: only the copy call commits a copy. `DELETE {repo}/-/transactions/{id}` removes a copy that
  stopped.
- A repeated call with the same id completes a copy that stopped. It reads the source again and
  publishes what the source has then, not what left it since the first call. After the commit it gets
  the same answer and copies nothing, also when the source has changed or is gone: use a new id for
  each copy.
- A write to the source waits until the copy ends, so `release` gets exactly the packages that the
  source has during the call. The first read of a new index of the source waits too.
- When the server stopped during a commit of the source, the copy completes that commit and rebuilds
  the index of the source first.
- A package that the metadata of the source names, but that is missing or has other bytes, makes the
  call `409` with the code `source_changed`, for example after a change by hand in the storage.
  `release` is not changed. The transaction stays open, and a repeated call reads the source again.
- A source with no packages is `404`, and a source that is the target is `400`. An id that is
  expired, or that a commit of uploads used, is `410`. A source or a target in `[rpm.proxies]` or
  `[deb.proxies]` is `409`.
- The caller needs the right to upload to the target. NORA has no read right for one repo, so each
  caller that can write can name each source.
- Retention counts the age of a copied package from the copy. A package that `release` had already
  keeps its age, and the copy does not change the dates of the source records.

Codes of the refusals. When a transaction call, a copy call or an upload with `X-Nora-Transaction`
is refused with one of these codes, the body is JSON, for example
`{"error": "expired", "message": "Transaction is expired"}`. The code is stable; the message is for
people. Repeat a copy call on `source_changed` only:

| Status | `error` | Meaning |
|--------|---------|---------|
| 404 | `not_open` | The id is not open: an upload or a commit needs an open transaction |
| 404 | `no_such_repository` | The source of the copy has no packages |
| 409 | `source_changed` | The source changed during the copy. Repeat the call |
| 409 | `published_with_other_bytes` | The target of the copy has a package at the same path with other bytes |
| 409 | `package_published` | The path of the upload is already published |
| 409 | `open_for_uploads` | A copy with an id that is open for uploads |
| 409 | `open_for_copy` | An open, an upload or a commit with an id that is open for a copy |
| 409 | `copy_of_another_source` | The id is of a copy of another source |
| 409 | `proxied` | The call names a repo in `[rpm.proxies]` or `[deb.proxies]` |
| 409 | `committed` | A `DELETE` of a committed transaction |
| 410 | `committed` | An upload or a copy with an id that a commit of uploads used, or an upload with the id of a completed copy |
| 410 | `expired` | The id is expired |

An upload with no `X-Nora-Transaction` to a proxied repo is `409` with a plain-text body.

Removal of an empty repo. Retention deletes packages and rebuilds the index, so a repo whose last
package is gone stays as an empty one. A rule with `remove_empty = true` removes it:

```toml
[[retention.rules]]
registry = "rpm"
name_glob = "ci-run-*"
older_than_days = 7
remove_empty = true
```

- Each retention run removes every hosted repo that has no package file and no package metadata in
  storage: the index, its signature and the kept `repomd.xml` copies with their repodata files. The
  repo is `404` from then on, and so is each pin of it. It does not matter when or how the repo
  became empty.
- An empty repo has no package for a rule to match, so the first rule for the registry (or `*`)
  whose `name_glob` matches `{repo}/`, or that has no `name_glob`, decides: `myrepo/*` and
  `ci-run-*` match, `myrepo/x86_64/*` does not. If that rule has no `remove_empty`, the repo stays.
- A repo in `[rpm.proxies]`, by its name or by a pattern, is never removed. A repo with a package
  that has no metadata yet (added directly to storage, see Reconcile) stays.
- The next upload to the same name makes the repo again.
- `nora retention-plan` and a run with `retention.dry_run = true` name the repos and remove nothing.
- A removal that fails is named in the failures of the run, and the next run removes the rest.
- `remove_empty` applies to rpm and deb. On a rule for another registry it does nothing, and NORA
  warns about it at startup.

Publish: `curl -u user:pass -T pkg.rpm http://nora:4000/rpm/myrepo/pkg.rpm`

Client `.repo` file:

```ini
[nora-myrepo]
name=NORA myrepo
baseurl=http://nora:4000/rpm/myrepo
enabled=1
gpgcheck=0
repo_gpgcheck=1
gpgkey=http://nora:4000/rpm/myrepo/repodata/repomd.xml.key
```

`gpgcheck=0` stays: NORA signs the repository metadata, not the packages
themselves. With signing disabled (`signing.enabled = false`), also set
`repo_gpgcheck=0`.

## Debian (APT)

Hosted repositories with server-generated indexes, in either apt layout
(chosen per package at publish): *flat* (indexes at the repo root, sources
line `deb <url>/deb/{repo} ./`) or *structured* (`dists/{distribution}/`
suites with components, sources line `deb <url>/deb/{repo} jammy main`).
Each `/deb/{repo}/` path is an independent repository; publishing or
deleting a package regenerates every affected index. Package control
paragraphs are parsed server-side from the .deb
(ar → control.tar.{,gz,xz,zst}) — no `dpkg-scanpackages` needed.

Pull-through proxy repositories: map a repo name to one upstream apt repo
(`[deb.proxies] debian = "https://deb.debian.org/debian"`). A proxied repo is
read-only (writes → 409); upstream indexes (dists/, including the upstream's
InRelease/Release.gpg) are served verbatim within `deb.metadata_ttl` seconds
(default 300), packages are cached forever, and a stale cache is served with
`x-nora-stale: true` when the upstream is down or its circuit breaker is open. `nora mirror deb --repo
<name> --dist <dist>` pre-fetches every package for fully offline
(air-gapped) clients. A name in `[deb.proxies]` / `NORA_DEB_PROXIES` can be a pattern, with the
rules of `[rpm.proxies]` above.

| Feature | Status | Notes |
|---------|--------|-------|
| `Packages` / `Packages.gz` | Full | Verbatim control paragraphs + Filename/Size/MD5sum/SHA1/SHA256 |
| `Release` (flat repo) | Full | MD5Sum + SHA256 sections, `Cache-Control: no-cache` |
| `dists/` layout (suites/components) | Full | `PUT ...?distribution=<dist>[&component=<comp>]`; per-dist Release + `{component}/binary-{arch}/Packages{,.gz}`; arch-`all` packages folded into every concrete arch index; upload path is free-form (`Filename` is repo-root-relative, `pool/` not required) |
| Package publish (`PUT {repo}/{name}.deb`) | Full | Control parsed and validated; invalid debs rejected; decompression bombs bounded |
| Package delete (`DELETE {repo}/{name}.deb`) | Full | Indexes regenerated; emptied distributions are removed |
| Package download | Full | Byte-identical |
| `InRelease` (clearsigned) / `Release.gpg` (detached) | Full | Signed on every regeneration (per distribution in the structured layout); verify via `signed-by` |
| Public key (`pubkey.gpg`) | Full | Armored, for the `signed-by` keyring; key auto-generated at first boot |
| Reconcile (`POST {repo}/-/reindex`) | Full | Heals out-of-band storage changes: drops orphan metadata, adopts added packages (into the flat layout — placement is upload-time intent), rebuilds + re-signs indexes |
| Package transactions (`{repo}/-/transactions/{id}`) | Full | Hosted repos only: many packages, published together with one index rebuild. A package keeps the `distribution` and `component` of its upload. The rules are those of [RPM](#rpm-yumdnf) |
| Copy of a repo (`POST {repo}/-/copy`) | Full | Hosted repos only: all packages of another hosted deb repo, copied on the server and published as one transaction. A package keeps its `distribution` and `component`. The rules are those of [RPM](#rpm-yumdnf) |
| by-hash | Full | A hosted repo says `Acquire-By-Hash: yes` and stores a `by-hash/SHA256/{sha256}` copy of each index file before the `Release` that lists it, so a client that has the `InRelease` from before a publish still gets the files it lists (see below). SHA256 only. Index files are served `Cache-Control: no-cache`. A proxied repo serves the upstream's by-hash files from the store (see below) |
| Translations / Contents indexes | — | Not generated (proxied repos pass them through) |
| Upstream proxy | Full | Per-repo pull-through via `[deb.proxies]`; digest quarantine via `[curation.deb]`. A package is never held in memory to read or serve it: a missing one is downloaded whole to a temp file, stored, then streamed from storage with its pin checked, and parallel requests for it share one download. A package above `deb.max_file_size` is 413 and not stored; a package the store refuses to write is served from the downloaded file. If the temp file cannot be created, the package is streamed from the upstream and not stored, and the stream breaks off at `deb.max_file_size`; with digest quarantine on, that request is 500. An upstream `429` for a file NORA holds no copy of is answered `429` with `Retry-After`, and that upstream is not asked again until then; a stale metadata copy is still served. While the circuit breaker is open, a stored index file past its TTL is served with `x-nora-stale: true` and the upstream is not asked. The window is each configured upstream's, so a rate limit on one repo's mirror does not answer for another repo; the circuit breaker stays one for the format. apt (2.6, 2.8) retries the `429` three times, 1, 2 and 4 seconds apart, and fails at once on a `404` (measured through NORA). `deb.upstream_429_retryable = false` (`NORA_DEB_UPSTREAM_429_RETRYABLE`) answers `404`, as 1.4.14 did (#1325). When NORA asks the upstream for an index file or a package it holds no copy of, live or below a pin, the answer is `404` only when the upstream answers `404` or another `4xx`; an open circuit breaker is `503` with `Retry-After`, and any other failure is `502`: a `5xx`, a timeout, a connection error, a body that breaks off |
| Offline mirror | Full | `nora mirror deb --repo <name> [--dist <dist>] [--component main] [--arch amd64]` warms the full package set |
| Removal of an empty repo | Full | Hosted repos only, off by default: a retention rule with `remove_empty = true` and `registry = "deb"` removes the indexes, the signatures and the kept `InRelease` copies with their by-hash files. The rules are those of [RPM](#rpm-yumdnf); a repo in `[deb.proxies]` is never removed |
| Pinned repo state | Full | `/deb/{repo}/@sha256:{digest}/` serves the repo as it was when NORA, or the NORA it proxies, served the `InRelease` with that sha256, for a proxied and a signed hosted repo. See below |

Pinned repo state. Each `InRelease` NORA serves to a `GET` is kept by its sha256 and its
path. For a proxied repo, an index file named `by-hash/{algorithm}/{hash}` is read from the
store with no upstream request; under `SHA256`, fetched bytes that do not match the name are
`502` and not stored. For a hosted repo, each index rebuild stores the
`by-hash/SHA256/{sha256}` copies, and the first keep of a state stores those that are missing
and whose stored bytes match. A client that pins a repo state:

1. Gets `/deb/{repo}/dists/{suite}/InRelease` (`/deb/{repo}/InRelease` for a flat repo). The
   answer names the pinned path in
   `Content-Location: /deb/{repo}/@sha256:{digest}/dists/{suite}/InRelease` when NORA kept
   that copy (or computes the sha256 of the body itself). `HEAD` keeps no copy and names no
   pin.
2. Uses `deb http://nora:4000/deb/{repo}/@sha256:{digest} {suite} main` (flat:
   `deb http://nora:4000/deb/{repo}/@sha256:{digest} ./`).

`GET /deb/{repo}/@sha256:{digest}/dists/{suite}/InRelease`:

- `200`: the kept bytes, unchanged, with `Cache-Control: max-age=31536000, immutable`.
- `404`: NORA kept no `InRelease` with this sha256 at this path and the upstream has none.
- `500`: the kept copy does not match its sha256.
- `502`: the upstream answered the pinned path with other bytes, which are not stored, or failed to
  answer, or the copy could not be stored.

For a proxied repo of which NORA kept no copy, it asks the upstream at the same pinned path
(`{upstream}/@sha256:{digest}/dists/{suite}/InRelease`) and keeps an answer whose sha256 is
`{digest}`, with the same rules as for rpm above.

An index file that the kept `InRelease` lists in its `SHA256` section is served with the
listed sha256, never other bytes: from the stored `by-hash/SHA256/{sha256}` copy, else from the
stored current copy when it still matches, else, for a proxied repo, from the upstream. When the
`InRelease` says `Acquire-By-Hash: yes`, NORA asks for `by-hash/SHA256/{sha256}`, then for the
same pinned path (`{upstream}/@sha256:{digest}/…`); else for the pinned path, then for the fixed
name. The second is asked only when the first gives no matching bytes. So an upstream NORA that
holds the pinned state serves the file after it moved on, and an upstream that is not a NORA still
serves it from the path it has. When neither gives bytes that match, the answer is `502` and
nothing is stored. For a hosted repo a listed file with no matching copy is `404`. Every other
path under the pin is the answer of the same path without it. `HEAD` of the pinned `InRelease`
answers as `GET` does; `HEAD` of a listed file answers from the store and fetches nothing. Limits:

- Only a read of the pinned `InRelease` itself asks the upstream for it. Until NORA holds that
  copy, an index file under the pin is the answer of the same path without it; apt reads the
  `InRelease` first.
- No detached signature is kept by digest: `Release` and `Release.gpg` beside the `InRelease`
  are `404` under a pin;
  apt uses `InRelease`.
- Only the signed part of the kept `InRelease` lists files. A file it lists twice with two
  different sha256 is `502`.
- A package under a pin is the package of the same path, not checked against the kept
  `InRelease`: apt checks it against the pinned `Packages` index.
- A listed index file that NORA never stored and the upstream no longer has is `502`.
- A package that was never pulled before the upstream removed it is `404`.
- A pin holds what NORA has stored. A listed index file is fetched the first time it is asked
  for, so a client that pins a state reads it soon after NORA served the `InRelease`.
- Nothing is pruned (#1412): kept `InRelease` copies and by-hash files stay in storage, and proxy-cache
  eviction leaves by-hash files. A rebuild of a hosted repo deletes no by-hash file that a kept
  `InRelease` or the one it replaces names, and deletes each other `by-hash/SHA256/{sha256}` copy.
  When it cannot read the `Release` or `InRelease` that it replaces, it fails with `500` before it
  writes or deletes an index file. One whose bytes do not match its stored sha256 names no file: the
  rebuild replaces it.
- Hosted repo: a pin holds the `InRelease` and the index files it lists, not the packages. A
  package is the current one: a package deleted or replaced since is `404` or the new bytes.
- Hosted repo: a state is kept when a client reads its `InRelease` with `GET`. A state that
  nobody read has no pin. The first read of a state waits for a publish of the repo in progress.
- An unsigned hosted repo (`signing.enabled = false`) has no `InRelease`, so it has no pin.
- Hosted repo: a retention rule with `remove_empty = true` removes the pins with the repo.
- An upload or a delete whose path starts with `@sha256:` is `400`.

Publish (flat): `curl -u user:pass -T pkg.deb http://nora:4000/deb/myrepo/pkg.deb`

Publish (structured):
`curl -u user:pass -T pkg.deb "http://nora:4000/deb/myrepo/pool/pkg.deb?distribution=jammy&component=main"`

Client setup:

```
curl -fsSL http://nora:4000/deb/myrepo/pubkey.gpg -o /etc/apt/keyrings/nora.asc
# flat
echo "deb [signed-by=/etc/apt/keyrings/nora.asc] http://nora:4000/deb/myrepo ./" \
  > /etc/apt/sources.list.d/nora.list
# structured
echo "deb [signed-by=/etc/apt/keyrings/nora.asc] http://nora:4000/deb/myrepo jammy main" \
  > /etc/apt/sources.list.d/nora.list
```

With signing disabled (`signing.enabled = false`), use `[trusted=yes]`
instead of `[signed-by=...]`.

## CPAN

Caching proxy for www.cpan.org. Distribution tarballs are immutably cached;
the package index uses TTL-based caching.

| Feature | Status | Notes |
|---------|--------|-------|
| Package index (`02packages.details.txt.gz`) | Full | TTL-cached |
| Module list (`03modlist.data.gz`) | Full | TTL-cached |
| Author directory (`01mailrc.txt.gz`) | Full | TTL-cached |
| Distribution download (`authors/id/*`) | Full | Immutable cache |
| Distribution publish | — | Proxy-only (read) |

The web UI groups cached releases by parsing archive filenames with a local
adaptation of `CPAN::DistnameInfo`. It supports modern `Dist-1.23` names and
legacy underscore, dot, and directly-attached version forms. `.meta` and
`.readme` sidecars are not fetched or parsed for grouping. Consequently, the
distribution page lists versions already cached by NORA; unparseable archive
names are omitted from the grouped author view. The exact rules and examples
are documented in [the CPAN proxy design](docs/design/2026-09-18-cpan-proxy-design.md#distribution-grouping-in-the-ui).

Client:
```bash
cpanm --from http://nora:4000/cpan Module::Name
```

## Composer (PHP)

Hosted packages and a pull-through cache of Composer repositories (Packagist by default), for
Composer 2. Off by default: `[composer] enabled = true` (`NORA_COMPOSER_ENABLED=true`, or
`composer` in `NORA_REGISTRIES_ENABLE`); `NORA_REGISTRIES_ENABLE=all` includes it. The design is
in [the Composer registry design](docs/design/2026-11-12-composer-registry-design.md).
Measured with Composer 2.2.6 and 2.11.2 (`composer audit` with 2.11.2; 2.2.6 has no `audit`), on
local storage and S3: install through the proxy with archives on another host, a second install
from an empty client cache, a hosted upload and install, `audit` reporting a known advisory, and,
under a minimum release age, a young release (one with only a git source included) not installed.

| Feature | Status | Notes |
|---------|--------|-------|
| Repository root (`/composer/packages.json`) | Full | Generated by NORA: `metadata-url` and the `security-advisories` `api-url` name NORA. With no upstream configured it also lists the hosted packages (`available-packages`) |
| Package metadata (`p2/{vendor}/{package}.json`, `…~dev.json`) | Full | Tagged versions and branch versions in separate files, as Composer asks for them; `Last-Modified` and `ETag` describe the document NORA serves (dated no earlier than the configuration that shapes it, so a restart or a curation reload makes clients fetch it once more); a matching `If-Modified-Since` or `If-None-Match` answers 304; with several upstreams, a 404 only when every one said so (502 when one failed) |
| Archive download (`dists/{vendor}/{package}/{version}/{reference}.{type}`) | Full | Hosted or cached; `Range` supported (206) |
| Security advisories (`GET`/`POST /composer/api/security-advisories/`) | Full | `composer audit`: forwarded to the upstream's advisories API (Packagist: `packagist.org/api/security-advisories/`); a hosted or internal name is never forwarded; at most 1000 distinct names per query (413 above; Composer sends 500 at a time); an upstream whose `packages.json` cannot be read, or is not a repository root, answers 502, never an empty result, as does one that offers advisories in its metadata only (no `api-url`); a query looks up only the names it asks about, whatever the registry holds; anonymous-read eligible, as `npm audit` is |
| Publish (`PUT /composer/packages/upload/{vendor}/{package}/{version}`) | Full | The zip is the request body; versions are immutable (409); a 201 means the version is listed — when the listing cannot be stored the upload fails (500) and can be retried; when the store cannot confirm whether it was stored, 503 and the version is kept (a retry may get 409) |
| Branch (dev) versions on publish | — | Refused (400): upload a tagged release |
| Delete or unpublish a version | — | Not implemented |
| Composer 1 (`providers` API) | — | Composer 2 (`metadata-url`, `p2/`) only |
| Search and package list endpoints | — | Not implemented |

Client configuration (`composer.json`):

```json
{
  "repositories": [
    { "type": "composer", "url": "http://nora:4000/composer" },
    { "packagist.org": false }
  ]
}
```

With authentication on: `composer config --global http-basic.nora.example <user> <token>` (the key
is the repository's host). `"config": { "secure-http": false }` is for a plain-http test setup only.
Publish:

```bash
curl -u user:token -X PUT --data-binary @pkg.zip \
  https://nora.example/composer/packages/upload/acme/greeter/1.0.0
```

`composer.json` is read from the zip root or its single top-level directory, as Composer reads an
archive; its `name` must be the path's `vendor/package`, and its `version`, when it has one, the
path's version. `v1.0` and `1.0.0` are the same version. NORA computes the `dist.shasum` (sha1).
A write is refused (403) outside the token's OIDC `namespace_scope`, checked on `vendor/package`.
Zip64 archives are not accepted.

Configuration, `[composer]` / `NORA_COMPOSER_*`:

| Setting | Variable | Default | Notes |
|---------|----------|---------|-------|
| `enabled` | `NORA_COMPOSER_ENABLED` | `false` | Opt-in; `all` includes it |
| `proxy` | `NORA_COMPOSER_PROXY` | `https://repo.packagist.org` | Upstream Composer repository; empty serves hosted packages only |
| `proxy_auth` | `NORA_COMPOSER_PROXY_AUTH` | — | `user:pass`, HTTP Basic, sent only to that upstream's origin |
| `proxies` | `NORA_COMPOSER_PROXIES` | — | Ordered upstreams, each a URL or `{ url, auth }` (variable: `url\|user:pass,url2`); the first that has a package serves it; replaces `proxy` |
| `proxy_timeout` | `NORA_COMPOSER_PROXY_TIMEOUT` | `30` | Seconds |
| `metadata_ttl` | `NORA_COMPOSER_METADATA_TTL` | `300` | Seconds a cached upstream document is served before it is revalidated |
| `serve_stale` | `NORA_COMPOSER_SERVE_STALE` | `true` | Serve the cached document when the upstream fails |
| `revalidate` | `NORA_COMPOSER_REVALIDATE` | `true` | Conditional requests (`ETag`, `Last-Modified`) for a stale document |
| `github_token` | `NORA_COMPOSER_GITHUB_TOKEN` | — | See below |
| `keep_source` | `NORA_COMPOSER_KEEP_SOURCE` | `true` | See below |

### Proxy cache and freshness

- NORA reads each upstream's `metadata-url` and advisories `api-url` from its `packages.json` (kept for
  `metadata_ttl`); without a `metadata-url` it asks `{upstream}/p2/%package%.json`.
- A package's `p2` document is cached as the upstream sent it and served with every `dist.url`
  rewritten to NORA and `dist.mirrors` dropped; the minified (`composer/2.0`) form is kept.
- An archive is fetched only from the URL the cached upstream metadata lists for that exact version
  and reference, so NORA is not an open proxy. It is cached permanently with a `.sha256` sidecar.
  The upstream's `dist.shasum` (sha1), when it gives one, is verified. Redirects are followed (at
  most 10); credentials never cross origins. Digest quarantine applies.
- Packagist points to archives on `api.github.com` (`…/zipball/…`), which allows an anonymous client
  60 requests an hour. `github_token` is sent as a Bearer token to `https://api.github.com` only,
  and never past a redirect off it.
- Composer falls back to cloning a version's `source` when a `dist` download fails, a download
  refused by curation included. With curation on, a proxied document lists only versions NORA serves
  an archive of, and none with a `source`, whatever `keep_source` says: NORA is the only way to
  install them. Without curation, `keep_source = false` lists a version NORA serves an archive of
  without its `source`.
- Storage: `composer/p2/{vendor}/{package}[~dev].json` (with `.meta` validators and `.origin`),
  `composer/dists/{vendor}/{package}/{version}/{reference}.{type}` (with `.sha256`),
  `composer/roots/{hash}.json`; uploaded packages under `composer/hosted/{vendor}/{package}/`
  (`versions/{normalized}.json`, `dists/{normalized}.zip` with `.sha256`, `p2.json`).

### Hosted packages and curation

- A package with any uploaded version is served only from its uploaded versions, never merged with an
  upstream's: a published name cannot be taken over by a package of the same name upstream.
- Namespace isolation: a name under `curation.internal_namespaces` (such as `acme/*`) is never asked
  of an upstream. What NORA cached of it before it became internal is still served from the cache;
  without a cached copy it is refused (403).
- Curation (`[curation.composer]`: `min_release_age`, `quarantine`, `quarantine_ttl`;
  `NORA_CURATION_COMPOSER_*`) judges a package by `vendor/package`, compared in lower case:
  blocklist and allowlist, minimum release age — from the version's `time` with
  `server.trust_upstream_dates = true`, otherwise from when NORA first saw the version listed
  (revalidating the metadata does not restart it) — and integrity pins.
- The web UI lists the packages NORA holds an archive of and, per package, its versions with the
  source of each (hosted or cached).

**Limitations (this release):**
- **Composer 1** (`providers`), **search** and package list endpoints are not served.
- **No `nora mirror`, `nora import` or retention** for Composer.
- **VCS sources**: only `dist` archives are served; a proxied version's `source` is listed as the
  upstream gives it, unless `keep_source = false`; with curation on, never, and a version with no
  archive NORA serves is not listed.
- **Dev versions** cannot be uploaded; **versions cannot be deleted**.

## Hugging Face Hub

Pull-through proxy for public models on huggingface.co, **opt-in**: `NORA_HF_ENABLED=true`
(`[hf] enabled = true`); `NORA_REGISTRIES_ENABLE=all` leaves it off. Upstream: `[hf] proxy` /
`NORA_HF_PROXY` (default `https://huggingface.co`; empty disables the upstream), timeout
`[hf] proxy_timeout` / `NORA_HF_PROXY_TIMEOUT` (default 30 s).

| Endpoint | Method | Status | Notes |
|----------|--------|--------|-------|
| `/hf/api/models/{repo}` | GET | Full | Model info; `xetHash` removed at any depth |
| `/hf/api/models/{repo}/revision/{rev}` | GET | Full | Revision as the client encoded it (`refs%2Fpr%2F1` stays one segment) |
| `/hf/api/models/{repo}/tree/{rev}[/{path}]` | GET | Full | Paginated listing; `Link rel="next"` moved under `/hf` |
| Other `GET /hf/api/models/…` | GET | Full | Passed through as JSON, without Xet; a body that is not JSON is a 502 |
| `/hf/api/models/{repo}/xet-read-token/…`, `xet-write-token/…` | GET | Refused (404) | NORA never serves Xet |
| `/hf/{repo}/resolve/{rev}/{file}` | HEAD | Full | Answered from the Hub's resolve answer (commit, etag, size); the CDN is not asked |
| `/hf/{repo}/resolve/{rev}/{file}` | GET | Full | Cached by digest; `Range` supported |
| `/hf/api/datasets/…`, `/hf/datasets/…` | * | — (501) | Models only in this release |
| Uploads (`POST`, `PUT`, `DELETE`, `PATCH`) | * | — (405) | Pull-through only |

Client: `HF_ENDPOINT=https://nora.example.com/hf hf download org/model` (also `hf_hub_download`,
`snapshot_download`). Measured with huggingface_hub 0.36.0, 1.0.0, 1.33.0, 2.0.0, 2.1.1 and 2.2.0
against a fixture Hub in the live Hub's shapes, and with 2.1.1 against huggingface.co: a regular
file, an LFS file of a Xet-backed repo, a legacy repo id (`gpt2`), revisions `refs/pr/N` and a
commit, every request through NORA.

### Proxy cache and freshness

- NORA follows the Hub's redirects itself — the relative 307 to its resolve cache, the 302 to its
  CDN for an LFS file — so no `Location` reaches the client and every byte comes through NORA.
  A redirect is followed only to the upstream's origin or, over https, to a CDN host: `[hf]
  cdn_hosts` / `NORA_HF_CDN_HOSTS` (comma-separated), each entry and the names under it, default
  `hf.co` and `huggingface.co` (the Hub's CDN, `us.aws.cdn.hf.co`, is one). An IP address
  matches as an address (`::1` and `0:0:0:0:0:0:0:1` are one), never as a suffix. http to a CDN
  host is followed only along a walk that has been http from an http upstream on (a test or a
  LAN mirror), never down from an https hop. An entry admits every port of its host, so
  `localhost` or an internal name does not belong in a production list. A redirect anywhere else
  is a 502 before that host is asked, for a HEAD as for a GET, and does not count toward opening
  the circuit breaker.
- A revision or path that decodes to a walk out of the repository — `main%2F..%2Fother`, `%5C..`
  — is refused before the upstream is asked; `refs%2Fpr%2F1` still goes as one segment.
- The Hub's resolve answer is asked on every download: it names the commit, which curation reads,
  and the file's digest. `main` therefore never goes stale, and the bytes come from the cache when
  NORA already holds that digest.
- Files are kept per repository by the digest the Hub names them by (`X-Linked-Etag`: the sha256 of
  an LFS file, the git blob sha1 of a regular one), under `hf/models/{repo}/blobs/{digest}`. A weight
  file that does not change across commits is downloaded once.
- On the way in, a file is checked against that digest with its last chunk held back until it
  matches: a corrupt file ends one chunk short and is not stored. The client sees the transfer end
  before the file is complete (for a file of one chunk, before any header): a streamed answer cannot
  change its status once it has begun, so there is no `502`. A file read back from the cache
  is checked against its pin the same way, and a copy that fails is dropped, so the next download
  fetches it again; a range read from the cache is not checked (a part cannot be rehashed), as for
  every format.
- A range request on a file not yet cached, a HEAD, and a file whose etag names no digest are passed
  through and not stored. A client that leaves early leaves nothing behind.
- Cached files count toward `[gc] proxy_cache_max_bytes` with rpm and deb, oldest first. Retention
  rules that name `hf` prune them (`older_than_days`, and `keep_last` counted in files); a `*` rule
  does not apply to the opt-in format.

### Curation

A download is named by its repository id and versioned by its commit: a rule on the repository
refuses before the upstream is asked, a rule on a commit holds for `main` when `main` resolves to it,
also for a file already cached. When curation can refuse by name (curation on, or an internal
namespace set), an alias — a legacy id such as `gpt2`, another case, a renamed repository — is
checked under its canonical id too, learned from the upstream (`HEAD /api/models/{id}`); if NORA
cannot learn it, enforcing curation refuses the download (502), while audit logs it under the
requested id and goes on. A commit no hop of the Hub's answer names is not "any version": an
allowlist of commits lets nothing through without one. `curation.min_release_age` with hf enabled is
refused at start: a Hub commit has no publish date NORA can read.

**Limitations (this release):**
- **Datasets and Spaces** are not served (501).
- **Public repositories only** — a client's token is never sent upstream, so a gated or private
  repository answers with the Hub's own refusal (its status, `X-Error-Code` and message).
- **One anonymous client at the Hub** — every request reaches the Hub from NORA's address without a
  token, so the Hub's anonymous rate limits are shared by every client behind NORA (cached files
  still cost a resolve request each). A `429` is handed on with `Retry-After`, `RateLimit` and
  `RateLimit-Policy`, by which huggingface_hub waits for the window to reset, and says it is a rate
  limit when the Hub's answer names no reason.
- **The Hub must be reachable** for a download: the resolve answer is asked every time, and there is
  no stale serving yet.
- **`HfFileSystem`** is not measured; its `paths-info` call is a `POST` and answers 405.
- **An alias and its canonical id are cached separately** (`gpt2` and `openai-community/gpt2`).
- **The web UI** counts cached files and their size on the dashboard and in `/api/ui/stats`, per repository in `/api/ui/hf/list`, but has no page that lists them yet.
- **`nora backup` includes the cache** — every stored weight file, which the next download would fetch
  again; there is no option to leave `hf/` out yet, so on a large cache keep it within
  `[gc] proxy_cache_max_bytes` or a retention rule before a backup.
- **S3**: set an `AbortIncompleteMultipartUpload` lifecycle rule on the bucket. A cache fill cut off
  during its upload (a restart) leaves multipart parts the object store keeps until they are aborted;
  NORA cannot abort them itself after a restart.

## Helm OCI

Helm charts are stored as OCI artifacts via the Docker registry endpoints. `helm push` and `helm pull` work through the standard `/v2/` API.

| Feature | Status | Notes |
|---------|--------|-------|
| `helm push` (OCI) | Full | Via Docker PUT manifest/blob |
| `helm pull` (OCI) | Full | Via Docker GET manifest/blob |
| Helm repo index (`index.yaml`) | — | Not implemented (OCI only) |

## Cross-Cutting Features

| Feature | Status | Notes |
|---------|--------|-------|
| Authentication (Bearer/Basic) | Full | Per-request token validation; see OIDC note below |
| Anonymous read | Full | `NORA_AUTH_ANONYMOUS_READ=true` |
| Rate limiting (429 + Retry-After) | Full | `tower_governor`, per-IP, documented in OpenAPI |
| 405 Method Not Allowed + Allow | Full | RFC 9110 §15.5.6, multi-method routes return Allow header |
| Prometheus metrics | Full | `/metrics` endpoint |
| Health check | Full | `/health` |
| Swagger/OpenAPI | Full | `/api-docs` |
| S3 backend | Full | AWS S3, Ceph RGW. Basic storage works on any S3-compatible; multi-replica write-serialization has a caveat — see note below. |
| GCS backend | Full | Native Google Cloud Storage (`storage.mode = "gcs"`): Workload Identity / service-account JSON / ambient credentials; endpoint override for emulators and Private Google Access. Same single-writer caveat as S3 for rpm/deb publishing (in-process publish lock). Hash-pinning (at-rest integrity verification) works on every backend: the pin is the `sha256` object metadata on S3/GCS. |
| Local filesystem backend | Full | Default, content-addressable |
| Activity log | Full | Recent push/pull in dashboard |
| Backup/restore | Full | CLI commands |
| Mirror CLI | Full | `nora mirror` for npm/pip/cargo/maven/docker/rpm/deb |

### OIDC authentication transport

OIDC JWT tokens are validated only on the **Bearer** authentication path.
Docker, twine, and Maven clients transmit credentials via HTTP Basic, and the
Basic-auth handler recognises htpasswd passwords and opaque API tokens (`nra_…`)
but does **not** attempt OIDC JWT validation on the password field. To use OIDC
workload identity from CI, send the JWT as a `Bearer` token (e.g.
`Authorization: Bearer <jwt>`) rather than as a `docker login` password. For
`docker login` specifically, use an opaque API token created via the UI or
`/api/tokens`. (#853)

### Storage backend notes

- **Multi-replica write-serialization needs conditional-write/CAS.** NORA's write lock
  (`publish_lock`) is safe under a **single writer** — one replica, or an RWO volume
  single-mounted so only one pod writes. Serializing concurrent writes across multiple
  replicas requires an object store with atomic conditional-write / compare-and-swap:
  AWS S3, Google Cloud Storage and Ceph RGW provide it; **Garage** (no consensus layer)
  and **SeaweedFS** (immature) do not — on those, run single-writer. Not every
  "S3-compatible" backend is equivalent here.
- **Conditional writes in NORA's storage layer.** It can create an object only where none is
  (`put_if_absent`) and replace one only while it is at the version that was read
  (`put_if_match`). Both are made only on a store where they are known to hold: the local disk,
  AWS S3, and Google Cloud Storage at an `https` endpoint of `googleapis.com` that is the default
  or set by `gcs_base_url` or `GOOGLE_BASE_URL` (one that only the service account key names does
  not count). Any other store refuses them. On the local disk `put_if_match` holds between the
  writers of one process. No format uses `put_if_match` yet, so the single-writer note above
  still applies.
