use crate::{
    App,
    app::Runtime,
    error::{Error, Result},
};
use axum::{
    body::Body,
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, TryStreamExt};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};
use sqlx::Row;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Instant};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::OwnedRwLockReadGuard,
};
use tokio_util::io::ReaderStream;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Artifact {
    pub id: String,
    pub package_id: String,
    pub registry: String,
    pub upstream_identity: String,
    pub version: String,
    pub filename: String,
    pub url: String,
    pub checksums: BTreeMap<String, String>,
    pub downloaded_at: Option<i64>,
    pub size: i64,
    pub content_type: Option<String>,
    pub is_sidecar: bool,
    #[serde(skip)]
    pub(crate) npm_integrity: Option<NpmIntegrity>,
    #[serde(skip)]
    body_sha256: Option<String>,
}
impl Artifact {
    fn from_row(row: sqlx::sqlite::SqliteRow) -> Result<Self> {
        Ok(Self {
            id: row.get("id"),
            package_id: row.get("package_id"),
            registry: row.get("registry"),
            upstream_identity: row.get("upstream_identity"),
            version: row.get("version"),
            filename: row.get("filename"),
            url: row.get("url"),
            checksums: serde_json::from_str(&row.get::<String, _>("checksums"))
                .map_err(|_| Error::bad("Invalid artifact checksums"))?,
            downloaded_at: row.get("downloaded_at"),
            size: row.get("size"),
            content_type: row.get("content_type"),
            is_sidecar: row.get("is_sidecar"),
            npm_integrity: row
                .get::<Option<String>, _>("npm_integrity")
                .map(|value| serde_json::from_str(&value))
                .transpose()
                .map_err(|_| Error::bad("Invalid npm integrity"))?,
            body_sha256: row.get("body_sha256"),
        })
    }
    pub fn expires_at(&self, runtime: &Runtime) -> Option<i64> {
        self.downloaded_at.and_then(|at| {
            runtime.settings.registries[&self.registry]
                .cache_lifetime_seconds
                .map(|ttl| at.saturating_add(ttl as i64))
        })
    }
    pub fn valid(&self, runtime: &Runtime, now: i64) -> bool {
        self.downloaded_at.is_some() && self.expires_at(runtime).is_none_or(|at| at > now)
    }
    pub fn path(&self, app: &App) -> PathBuf {
        app.dir.join("artifacts").join(&self.id)
    }
}
const ARTIFACT_SELECT: &str = "SELECT a.*, i.npm_integrity, i.body_sha256 FROM artifacts a LEFT JOIN artifact_integrity i ON i.artifact_id=a.id";

pub async fn artifact(app: &App, id: &str) -> Result<Artifact> {
    Artifact::from_row(
        sqlx::query(&format!("{ARTIFACT_SELECT} WHERE a.id=?"))
            .bind(id)
            .fetch_optional(&app.db)
            .await?
            .ok_or_else(Error::not_found)?,
    )
}
pub struct ArtifactInput<'a> {
    pub registry: &'a str,
    pub package: &'a str,
    pub version: &'a str,
    pub filename: &'a str,
    pub url: &'a str,
    pub checksums: BTreeMap<String, String>,
    pub sidecar: bool,
}
pub(crate) fn artifact_key(
    registry: &str,
    upstream: &str,
    package: &str,
    version: &str,
    filename: &str,
) -> String {
    crate::auth::digest(
        &serde_json::to_string(&(registry, upstream, package, version, filename)).unwrap(),
    )
}
pub async fn register(app: &App, runtime: &Runtime, input: ArtifactInput<'_>) -> Result<Artifact> {
    register_with_integrity(app, runtime, input, None).await
}

pub(crate) fn validate_artifact(runtime: &Runtime, input: &ArtifactInput<'_>) -> Result<()> {
    if input.filename.is_empty() || input.filename.contains(['/', '\\', '\0', '\r', '\n']) {
        return Err(Error::upstream("Invalid upstream filename"));
    }
    validate_url(runtime, input.registry, input.url)?;
    Ok(())
}

pub(crate) async fn register_with_integrity(
    app: &App,
    runtime: &Runtime,
    input: ArtifactInput<'_>,
    integrity: Option<NpmIntegrity>,
) -> Result<Artifact> {
    validate_artifact(runtime, &input)?;
    let ArtifactInput {
        registry,
        package,
        version,
        filename,
        url,
        checksums,
        sidecar,
    } = input;
    let identity = &runtime.settings.registries[registry].upstream_url;
    let key = artifact_key(registry, identity, package, version, filename);
    let select = format!("{ARTIFACT_SELECT} WHERE a.key=?");
    let serialized = serde_json::to_string(&checksums).unwrap();
    let row = if let Some(row) = sqlx::query(&select)
        .bind(&key)
        .fetch_optional(&app.db)
        .await?
    {
        row
    } else {
        let package_id = app.package(registry, package).await?;
        sqlx::query("INSERT INTO artifacts(id,key,package_id,registry,upstream_identity,version,filename,url,checksums,is_sidecar) VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT(key) DO NOTHING")
            .bind(uuid::Uuid::new_v4().to_string()).bind(&key).bind(package_id).bind(registry).bind(identity)
            .bind(version).bind(filename).bind(url).bind(&serialized).bind(sidecar).execute(&app.db).await?;
        sqlx::query(&select).bind(&key).fetch_one(&app.db).await?
    };
    let item = Artifact::from_row(row)?;
    if item.url == url && item.checksums == checksums && item.npm_integrity == integrity {
        return Ok(item);
    }
    let _write = app.artifact_lock(&item.id).write_owned().await;
    let current = artifact(app, &item.id).await?;
    let changed = current.checksums != checksums || current.npm_integrity != integrity;
    let legacy_npm_upgrade =
        registry == "npm" && current.npm_integrity.is_none() && integrity.is_some();
    let mut tx = app.db.begin().await?;
    if changed {
        let update = if legacy_npm_upgrade {
            "UPDATE artifacts SET url=?,checksums=? WHERE id=?"
        } else {
            "UPDATE artifacts SET url=?,checksums=?,downloaded_at=NULL,size=0,content_type=NULL WHERE id=?"
        };
        sqlx::query(update)
            .bind(url)
            .bind(serialized)
            .bind(&item.id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO artifact_integrity(artifact_id,npm_integrity) VALUES(?,?) ON CONFLICT(artifact_id) DO UPDATE SET npm_integrity=excluded.npm_integrity,body_sha256=NULL")
            .bind(&item.id).bind(integrity.map(|value| serde_json::to_string(&value).unwrap()))
            .execute(&mut *tx).await?;
    } else if current.url != url {
        sqlx::query("UPDATE artifacts SET url=? WHERE id=?")
            .bind(url)
            .bind(&item.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if changed && !legacy_npm_upgrade && !crate::config::is_distro(registry) {
        remove_body(item.path(app)).await?;
    }
    artifact(app, &item.id).await
}
pub fn validate_url(runtime: &Runtime, kind: &str, value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| Error::upstream("Invalid upstream URL"))?;
    let config = &runtime.settings.registries[kind];
    let upstream = Url::parse(&config.upstream_url)
        .map_err(|_| Error::upstream("Invalid upstream configuration"))?;
    let allowed = url.host_str().is_some_and(|host| {
        Some(host) == upstream.host_str()
            || config
                .allowed_artifact_hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(host))
    });
    if !matches!(url.scheme(), "http" | "https")
        || !allowed
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(Error::upstream(
            "Upstream URL host is not allowed; update allowed artifact hosts in Settings",
        ));
    }
    Ok(url)
}
pub async fn upstream(
    runtime: &Runtime,
    kind: &str,
    mut method: Method,
    url: &str,
    mut headers: HeaderMap,
    mut body: Option<bytes::Bytes>,
) -> Result<reqwest::Response> {
    let mut url = validate_url(runtime, kind, url)?;
    for _ in 0..6 {
        let mut request = runtime.clients[kind]
            .request(method.clone(), url.clone())
            .headers(headers.clone());
        if let Some(body) = &body {
            request = request.body(body.clone());
        }
        let response = request
            .send()
            .await
            .map_err(|_| Error::upstream("Unable to reach upstream"))?;
        if matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            let target = response
                .headers()
                .get("location")
                .and_then(|h| h.to_str().ok())
                .ok_or_else(|| Error::upstream("Invalid upstream redirect"))?;
            url = validate_url(
                runtime,
                kind,
                url.join(target)
                    .map_err(|_| Error::upstream("Invalid upstream redirect"))?
                    .as_str(),
            )?;
            if response.status() == StatusCode::SEE_OTHER && method != Method::HEAD {
                method = Method::GET;
                body = None;
                for name in [
                    "content-type",
                    "content-encoding",
                    "content-length",
                    "transfer-encoding",
                ] {
                    headers.remove(name);
                }
            }
            continue;
        }
        return Ok(response);
    }
    Err(Error::upstream("Too many upstream redirects"))
}
pub(crate) struct FetchLog<'a> {
    registry: &'a str,
    resource_kind: &'static str,
    method: Method,
    host: String,
    path: String,
    started: Instant,
}
impl<'a> FetchLog<'a> {
    pub(crate) fn new(
        registry: &'a str,
        resource_kind: &'static str,
        method: Method,
        url: &str,
    ) -> Self {
        // Only retain safe URL components: queries can contain signed download credentials.
        let parsed = Url::parse(url).ok();
        let fetch = Self {
            registry,
            resource_kind,
            method,
            host: parsed
                .as_ref()
                .and_then(Url::host_str)
                .unwrap_or("")
                .to_owned(),
            path: parsed.as_ref().map(Url::path).unwrap_or("").to_owned(),
            started: Instant::now(),
        };
        tracing::info!(registry, resource_kind, method=%fetch.method, host=%fetch.host, path=%fetch.path, "Upstream fetch started");
        fetch
    }
    pub(crate) fn finish<T>(&self, result: &Result<T>, status: Option<u16>, bytes: u64) {
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        match result {
            Ok(_) => {
                tracing::info!(registry=self.registry, resource_kind=self.resource_kind, method=%self.method, host=%self.host, path=%self.path, status=?status, bytes, elapsed_ms, "Upstream fetch completed");
            }
            Err(error) if error.0 == StatusCode::INTERNAL_SERVER_ERROR => {
                tracing::error!(registry=self.registry, resource_kind=self.resource_kind, method=%self.method, host=%self.host, path=%self.path, status=?status, bytes, elapsed_ms, error=%error.1, "Upstream fetch failed");
            }
            Err(error) => {
                tracing::warn!(registry=self.registry, resource_kind=self.resource_kind, method=%self.method, host=%self.host, path=%self.path, status=?status, bytes, elapsed_ms, error=%error.1, "Upstream fetch failed");
            }
        }
    }
}
pub async fn metadata(
    app: &App,
    runtime: &Runtime,
    kind: &str,
    url: &str,
    accept: &str,
) -> Result<(Vec<u8>, String)> {
    metadata_with(
        app,
        runtime,
        kind,
        url,
        accept,
        false,
        |bytes, content_type, _| {
            validate_metadata(kind, url, content_type, bytes)?;
            Ok((bytes.to_vec(), content_type.to_owned()))
        },
    )
    .await
}

pub(crate) async fn metadata_with<T>(
    app: &App,
    runtime: &Runtime,
    kind: &str,
    url: &str,
    accept: &str,
    force: bool,
    parse: impl Fn(&[u8], &str, Option<&Url>) -> Result<T>,
) -> Result<T> {
    let key = crate::auth::digest(&format!("{kind}\n{url}\n{accept}"));
    let _lock = app
        .artifact_lock(&format!("metadata:{key}"))
        .write_owned()
        .await;
    let cached = sqlx::query("SELECT m.*, s.url AS source_url FROM metadata m LEFT JOIN metadata_sources s ON s.key=m.key WHERE m.key=?")
        .bind(&key)
        .fetch_optional(&app.db)
        .await?;
    let mut parsed = cached.as_ref().and_then(|row| {
        let bytes: Vec<u8> = row.get("body");
        let content_type: String = row.get("content_type");
        let source = row
            .get::<Option<String>, _>("source_url")
            .and_then(|url| Url::parse(&url).ok());
        parse(&bytes, &content_type, source.as_ref()).ok()
    });
    if !force
        && let Some(row) = &cached
        && app.now().saturating_sub(row.get::<i64, _>("fetched_at"))
            < runtime.settings.registries[kind].metadata_freshness_seconds as i64
        && let Some(value) = parsed.take()
    {
        tracing::debug!(
            registry = kind,
            resource_kind = "metadata",
            cache = "hit",
            "Cache outcome"
        );
        return Ok(value);
    }
    tracing::debug!(
        registry = kind,
        resource_kind = "metadata",
        cache = if cached.is_some() { "expired" } else { "miss" },
        "Cache outcome"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "accept",
        accept
            .parse()
            .map_err(|_| Error::bad("Invalid Accept header"))?,
    );
    if !force
        && parsed.is_some()
        && let Some(row) = &cached
    {
        if let Some(etag) = row.get::<Option<String>, _>("etag")
            && let Ok(value) = etag.parse()
        {
            headers.insert("if-none-match", value);
        }
        if let Some(modified) = row.get::<Option<String>, _>("last_modified")
            && let Ok(value) = modified.parse()
        {
            headers.insert("if-modified-since", value);
        }
    }
    let fetch = FetchLog::new(kind, "metadata", Method::GET, url);
    let mut status = None;
    let mut transferred = 0;
    let fetched = async {
        let response = upstream(runtime, kind, Method::GET, url, headers, None).await?;
        status = Some(response.status().as_u16());
        if response.status() == StatusCode::NOT_MODIFIED {
            let row = cached.as_ref().filter(|_| parsed.is_some() && !force)
                .ok_or_else(|| Error::upstream("Unexpected upstream 304"))?;
            let final_url = response.url();
            let source: Option<String> = row.get("source_url");
            let value = if source.as_deref() == Some(final_url.as_str()) {
                parsed.take().unwrap()
            } else {
                let bytes: Vec<u8> = row.get("body");
                let content_type: String = row.get("content_type");
                parse(&bytes, &content_type, Some(final_url))?
            };
            let mut tx = app.db.begin().await?;
            sqlx::query("UPDATE metadata SET fetched_at=? WHERE key=?").bind(app.now()).bind(&key).execute(&mut *tx).await?;
            sqlx::query(STORE_METADATA_SOURCE).bind(&key).bind(final_url.as_str()).execute(&mut *tx).await?;
            tx.commit().await?;
            tracing::debug!(registry=kind, resource_kind="metadata", cache="revalidated", "Cache outcome");
            return Ok(value);
        }
        if response.status() != StatusCode::OK {
            return Err(match response.status() {
                StatusCode::NOT_FOUND => Error::not_found(),
                StatusCode::GONE if kind == "go" => Error(StatusCode::GONE, "Go resource is unavailable".into()),
                _ => Error::upstream("Upstream metadata request failed"),
            });
        }
        let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/json").to_owned();
        let etag = response.headers().get("etag").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let modified = response.headers().get("last-modified").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let source = response.url().clone();
        let mut bytes = Vec::new(); let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await { let chunk = chunk.map_err(|_| Error::upstream("Interrupted metadata response"))?; transferred += chunk.len() as u64; if bytes.len() + chunk.len() > 64 * 1024 * 1024 { return Err(Error::upstream("Metadata exceeds 64 MiB limit")); } bytes.extend_from_slice(&chunk); }
        let value = parse(&bytes, &content_type, Some(&source))?;
        let mut tx = app.db.begin().await?;
        sqlx::query("INSERT INTO metadata(key,registry,body,content_type,etag,last_modified,fetched_at) VALUES(?,?,?,?,?,?,?) ON CONFLICT(key) DO UPDATE SET body=excluded.body,content_type=excluded.content_type,etag=excluded.etag,last_modified=excluded.last_modified,fetched_at=excluded.fetched_at")
            .bind(&key).bind(kind).bind(&bytes).bind(&content_type).bind(etag).bind(modified).bind(app.now()).execute(&mut *tx).await?;
        sqlx::query(STORE_METADATA_SOURCE)
            .bind(&key).bind(source.as_str()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(value)
    }.await;
    fetch.finish(&fetched, status, transferred);
    match fetched {
        Ok(value) => Ok(value),
        Err(error)
            if !force
                && !matches!(error.0, StatusCode::NOT_FOUND | StatusCode::GONE)
                && parsed.is_some() =>
        {
            tracing::warn!(registry=kind, resource_kind="metadata", host=%fetch.host, path=%fetch.path, cache="stale", error=%error.1, "Serving stale metadata after upstream failure");
            Ok(parsed.unwrap())
        }
        Err(error) => Err(error),
    }
}
const STORE_METADATA_SOURCE: &str = "INSERT INTO metadata_sources(key,url) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET url=excluded.url";

fn validate_metadata(kind: &str, url: &str, content_type: &str, bytes: &[u8]) -> Result<()> {
    // Cargo config is a JSON document; crate index resources are JSON Lines.
    // Upstream content types do not reliably distinguish these resources.
    let cargo_config =
        kind == "cargo" && Url::parse(url).is_ok_and(|url| url.path().ends_with("/config.json"));
    if cargo_config {
        let config: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|_| Error::upstream("Invalid upstream Cargo config"))?;
        let url = config["dl"]
            .as_str()
            .and_then(|value| Url::parse(value).ok());
        if !url.is_some_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host()) {
            return Err(Error::upstream("Invalid Cargo download URL"));
        }
    } else if (kind == "npm" || (kind != "cargo" && content_type.contains("json")))
        && serde_json::from_slice::<serde_json::Value>(bytes).is_err()
    {
        return Err(Error::upstream("Invalid upstream JSON metadata"));
    }
    if kind == "cargo" && !cargo_config {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| Error::upstream("Invalid Cargo index encoding"))?;
        if text.is_empty() {
            return Err(Error::upstream("Empty Cargo index"));
        }
        for line in text.lines() {
            let row: serde_json::Value = serde_json::from_str(line)
                .map_err(|_| Error::upstream("Invalid Cargo index entries"))?;
            if row["vers"].as_str().is_none()
                || row["name"].as_str().is_none()
                || !row["cksum"].as_str().is_some_and(|value| {
                    value.len() == 64 && value.bytes().all(|x| x.is_ascii_hexdigit())
                })
            {
                return Err(Error::upstream("Invalid Cargo index entry"));
            }
        }
    }
    Ok(())
}

pub(crate) struct Temporary(pub(crate) PathBuf);
impl Temporary {
    pub(crate) fn disarm(&mut self) {
        self.0.clear();
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}
async fn download(
    app: &App,
    runtime: &Runtime,
    artifact: &Artifact,
    user_id: Option<&str>,
) -> Result<()> {
    let _permit = runtime.downloads.acquire().await;
    crate::osv::check(app, runtime, artifact).await?;
    crate::release_age::ensure_allowed(app, runtime, artifact).await?;
    let fetch = FetchLog::new(&artifact.registry, "artifact", Method::GET, &artifact.url);
    let mut status = None;
    let mut transferred = 0;
    let result = download_inner(
        app,
        runtime,
        artifact,
        user_id,
        &mut status,
        &mut transferred,
    )
    .await;
    fetch.finish(&result, status, transferred);
    result
}
async fn download_inner(
    app: &App,
    runtime: &Runtime,
    artifact: &Artifact,
    user_id: Option<&str>,
    status: &mut Option<u16>,
    transferred: &mut u64,
) -> Result<()> {
    let path = app.dir.join("tmp").join(uuid::Uuid::new_v4().to_string());
    let temporary = Temporary(path.clone());
    let mut headers = HeaderMap::new();
    headers.insert("accept-encoding", "identity".parse().unwrap());
    let response = upstream(
        runtime,
        &artifact.registry,
        Method::GET,
        &artifact.url,
        headers,
        None,
    )
    .await?;
    *status = Some(response.status().as_u16());
    if response.status() != StatusCode::OK {
        return Err(match response.status() {
            StatusCode::NOT_FOUND => Error::not_found(),
            StatusCode::GONE if artifact.registry == "go" => {
                Error(StatusCode::GONE, "Go resource is unavailable".into())
            }
            status if artifact_url_rejected(status) && artifact.registry == "npm" => {
                Error(status, "Upstream artifact request failed".into())
            }
            _ => Error::upstream("Upstream artifact request failed"),
        });
    }
    if response
        .headers()
        .get_all("content-encoding")
        .iter()
        .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(Error::upstream("Upstream ignored identity encoding"));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let expected_length = response.content_length();
    let mut file = tokio::fs::File::create(&path).await?;
    let mut hashes = BodyHashes::default();
    let mut size = 0i64;
    let mut stream = response.bytes_stream();
    crate::stats::record(
        app,
        &artifact.package_id,
        user_id,
        crate::stats::Delta {
            upstream_downloads: 1,
            ..Default::default()
        },
    )
    .await?;
    let result = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::upstream("Interrupted artifact download"))?;
            size += chunk.len() as i64;
            *transferred += chunk.len() as u64;
            hashes.update(&chunk);
            file.write_all(&chunk).await?;
        }
        if expected_length.is_some_and(|length| length != size as u64) {
            return Err(Error::upstream("Incomplete artifact download"));
        }
        let sha256 = hashes.verify(artifact)?;
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&path, artifact.path(app)).await?;
        let mut tx = app.db.begin().await?;
        sqlx::query("UPDATE artifacts SET downloaded_at=?,size=?,content_type=? WHERE id=?")
            .bind(app.now())
            .bind(size)
            .bind(content_type)
            .bind(&artifact.id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(STORE_BODY_HASH)
            .bind(&artifact.id)
            .bind(sha256)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    crate::stats::record(
        app,
        &artifact.package_id,
        user_id,
        crate::stats::Delta {
            upstream_bytes: size,
            ..Default::default()
        },
    )
    .await?;
    drop(temporary);
    result
}
const STORE_BODY_HASH: &str = "INSERT INTO artifact_integrity(artifact_id,body_sha256) VALUES(?,?) ON CONFLICT(artifact_id) DO UPDATE SET body_sha256=excluded.body_sha256";

pub(crate) fn artifact_url_rejected(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::GONE
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NpmIntegrity {
    algorithm: String,
    digests: std::collections::BTreeSet<String>,
}

pub(crate) fn npm_integrity(value: &str) -> Option<NpmIntegrity> {
    let algorithms = [("sha1", 20), ("sha256", 32), ("sha384", 48), ("sha512", 64)];
    let mut digests = BTreeMap::<usize, std::collections::BTreeSet<String>>::new();
    for item in value.split_whitespace() {
        if let Some((algorithm, encoded)) = item.split_once('-')
            && let Some(rank) = algorithms.iter().position(|(name, _)| *name == algorithm)
            && let Ok(bytes) = STANDARD.decode(encoded.split('?').next().unwrap_or(encoded))
            && bytes.len() == algorithms[rank].1
        {
            digests
                .entry(rank)
                .or_default()
                .insert(bytes.iter().map(|b| format!("{b:02x}")).collect());
        }
    }
    digests.pop_last().map(|(rank, digests)| NpmIntegrity {
        algorithm: algorithms[rank].0.into(),
        digests,
    })
}

#[derive(Default)]
struct BodyHashes {
    sha1: Sha1,
    sha256: Sha256,
    sha384: Sha384,
    sha512: Sha512,
}

impl BodyHashes {
    fn update(&mut self, bytes: &[u8]) {
        self.sha1.update(bytes);
        self.sha256.update(bytes);
        self.sha384.update(bytes);
        self.sha512.update(bytes);
    }

    fn verify(self, item: &Artifact) -> Result<String> {
        let sha256 = format!("{:x}", self.sha256.finalize());
        let actual = BTreeMap::from([
            ("sha1", format!("{:x}", self.sha1.finalize())),
            ("sha256", sha256.clone()),
            ("sha384", format!("{:x}", self.sha384.finalize())),
            ("sha512", format!("{:x}", self.sha512.finalize())),
        ]);
        let matches = if let Some(integrity) = &item.npm_integrity {
            actual
                .get(integrity.algorithm.as_str())
                .is_some_and(|hash| integrity.digests.contains(hash))
        } else {
            item.checksums.iter().all(|(algorithm, expected)| {
                actual
                    .get(algorithm.as_str())
                    .is_none_or(|hash| hash.eq_ignore_ascii_case(expected))
            })
        };
        if !matches {
            return Err(Error::upstream("Artifact checksum mismatch"));
        }
        Ok(sha256)
    }
}

async fn verify_cached_body(app: &App, item: &mut Artifact) -> Result<bool> {
    if item.body_sha256.is_some() {
        return Ok(true);
    }
    let file = tokio::fs::File::open(item.path(app)).await?;
    if file.metadata().await?.len() != item.size as u64 {
        return Ok(false);
    }
    let mut hashes = BodyHashes::default();
    let mut stream = ReaderStream::new(file);
    while let Some(chunk) = stream.next().await {
        hashes.update(&chunk?);
    }
    let Ok(sha256) = hashes.verify(item) else {
        return Ok(false);
    };
    sqlx::query(STORE_BODY_HASH)
        .bind(&item.id)
        .bind(&sha256)
        .execute(&app.db)
        .await?;
    item.body_sha256 = Some(sha256);
    Ok(true)
}
struct Delivery {
    app: Arc<App>,
    package_id: String,
    bytes: i64,
    user_id: Option<String>,
    _lease: OwnedRwLockReadGuard<()>,
}
impl Delivery {
    fn record(&mut self, bytes: usize) {
        self.bytes += bytes as i64;
    }
}
impl Drop for Delivery {
    fn drop(&mut self) {
        let (app, id, bytes, user_id) = (
            self.app.clone(),
            self.package_id.clone(),
            self.bytes,
            self.user_id.clone(),
        );
        if bytes > 0 {
            self.app.deliveries.spawn(async move {
                if let Err(error) = crate::stats::record(
                    &app,
                    &id,
                    user_id.as_deref(),
                    crate::stats::Delta {
                        client_bytes: bytes,
                        ..Default::default()
                    },
                )
                .await
                {
                    tracing::error!(message=%error.1,"Unable to record delivery bytes");
                }
            });
        }
    }
}
pub fn byte_range(headers: &HeaderMap, size: u64) -> Result<Option<(u64, u64)>> {
    let Some(value) = headers.get("range") else {
        return Ok(None);
    };
    let invalid = || {
        Error(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "Invalid byte range".into(),
        )
    };
    let range = value
        .to_str()
        .map_err(|_| invalid())?
        .strip_prefix("bytes=")
        .ok_or_else(invalid)?;
    if range.contains(',') || size == 0 {
        return Err(invalid());
    }
    let (start, end) = range.split_once('-').ok_or_else(invalid)?;
    let (start, end) = if start.is_empty() {
        let suffix: u64 = end.parse().map_err(|_| invalid())?;
        if suffix == 0 {
            return Err(invalid());
        }
        (size.saturating_sub(suffix), size - 1)
    } else {
        let start: u64 = start.parse().map_err(|_| invalid())?;
        let end = if end.is_empty() {
            size - 1
        } else {
            end.parse::<u64>().map_err(|_| invalid())?.min(size - 1)
        };
        (start, end)
    };
    if start > end || start >= size {
        return Err(invalid());
    }
    Ok(Some((start, end)))
}
fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|values| {
            values
                .split(',')
                .any(|v| v.trim() == "*" || v.trim().trim_start_matches("W/") == etag)
        })
}
pub fn metadata_response(
    bytes: Vec<u8>,
    content_type: &str,
    headers: &HeaderMap,
    method: &Method,
) -> Response {
    let etag = format!("\"{}\"", crate::auth::digest(&STANDARD.encode(&bytes)));
    let unchanged = matches_etag(headers, &etag);
    let mut response = Response::new(if unchanged || method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes.clone())
    });
    if unchanged {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
    } else {
        response
            .headers_mut()
            .insert("content-length", bytes.len().into());
    }
    response.headers_mut().insert("etag", etag.parse().unwrap());
    response
        .headers_mut()
        .insert("content-type", content_type.parse().unwrap());
    response
        .headers_mut()
        .insert("cache-control", "no-cache".parse().unwrap());
    response
        .headers_mut()
        .insert("vary", "Accept, Authorization".parse().unwrap());
    response
}
pub async fn serve(
    app: Arc<App>,
    kind: &str,
    id: &str,
    filename: Option<&str>,
    headers: HeaderMap,
    method: Method,
    user_id: Option<String>,
) -> Result<Response> {
    serve_attempt(app, (kind, id, filename), headers, method, user_id, true).await
}

pub(crate) async fn serve_attempt(
    app: Arc<App>,
    target: (&str, &str, Option<&str>),
    headers: HeaderMap,
    method: Method,
    user_id: Option<String>,
    count_request: bool,
) -> Result<Response> {
    let (kind, id, filename) = target;
    let _maintenance = app.maintenance.read().await;
    let lock = app.artifact_lock(id);
    let mut lease = lock.clone().read_owned().await;
    let mut item = artifact(&app, id).await?;
    if item.registry != kind || filename.is_some_and(|name| item.filename != name) {
        return Err(Error::not_found());
    }
    let runtime = app.snapshot().await;
    if item.upstream_identity != runtime.settings.registries[kind].upstream_url {
        return Err(Error(
            StatusCode::GONE,
            "Upstream changed; refresh package metadata".into(),
        ));
    }
    let mut valid =
        item.valid(&runtime, app.now()) && tokio::fs::try_exists(item.path(&app)).await?;
    if valid && item.body_sha256.is_none() {
        drop(lease);
        let write = lock.clone().write_owned().await;
        item = artifact(&app, id).await?;
        valid = item.valid(&runtime, app.now()) && tokio::fs::try_exists(item.path(&app)).await?;
        if valid && !verify_cached_body(&app, &mut item).await? {
            evict_language_body(&app, &item).await?;
            valid = false;
        }
        lease = tokio::sync::OwnedRwLockWriteGuard::downgrade(write);
    }
    tracing::debug!(registry=kind, resource_kind="artifact", artifact_id=id, filename=%item.filename, version=%item.version, cache=if valid { "hit" } else { "miss" }, "Cache outcome");
    if method == Method::HEAD && !valid {
        crate::osv::ensure_allowed(&app, &item.id).await?;
        crate::release_age::ensure_allowed(&app, &runtime, &item).await?;
        drop(lease);
        let fetch = FetchLog::new(kind, "artifact", Method::HEAD, &item.url);
        let response = upstream(
            &runtime,
            kind,
            Method::HEAD,
            &item.url,
            HeaderMap::new(),
            None,
        )
        .await;
        let status = response
            .as_ref()
            .ok()
            .map(|response| response.status().as_u16());
        let outcome = response
            .as_ref()
            .map(|_| ())
            .map_err(|error| Error(error.0, error.1.clone()));
        let outcome = outcome.and_then(|()| {
            if status.is_some_and(|status| (200..300).contains(&status) || status == 304) {
                Ok(())
            } else {
                Err(Error::upstream("Upstream HEAD request failed"))
            }
        });
        fetch.finish(&outcome, status, 0);
        let response = response?;
        let mut result = Response::new(Body::empty());
        *result.status_mut() = response.status();
        for name in [
            "content-type",
            "content-length",
            "last-modified",
            "etag",
            "accept-ranges",
        ] {
            if let Some(value) = response.headers().get(name) {
                result.headers_mut().insert(name, value.clone());
            }
        }
        result
            .headers_mut()
            .insert("cache-control", "no-cache".parse().unwrap());
        return Ok(result);
    }
    if method == Method::GET && count_request {
        crate::stats::record(
            &app,
            &item.package_id,
            user_id.as_deref(),
            crate::stats::Delta {
                requests: 1,
                hits: i64::from(valid),
                misses: i64::from(!valid),
                last_access: Some(app.now()),
                ..Default::default()
            },
        )
        .await?;
    }
    if !valid {
        drop(lease);
        let write = lock.clone().write_owned().await;
        item = artifact(&app, id).await?;
        let latest = app.snapshot().await;
        if item.upstream_identity != latest.settings.registries[kind].upstream_url {
            return Err(Error(
                StatusCode::GONE,
                "Upstream changed; refresh package metadata".into(),
            ));
        }
        valid = item.valid(&latest, app.now())
            && tokio::fs::try_exists(item.path(&app)).await?
            && verify_cached_body(&app, &mut item).await?;
        if valid {
            tracing::debug!(
                registry = kind,
                resource_kind = "artifact",
                artifact_id = id,
                cache = "hit_after_wait",
                "Cache outcome"
            );
        }
        if !valid {
            evict_language_body(&app, &item).await?;
            if let Err(error) = download(&app, &latest, &item, user_id.as_deref()).await {
                crate::stats::record(
                    &app,
                    &item.package_id,
                    user_id.as_deref(),
                    crate::stats::Delta {
                        failures: 1,
                        ..Default::default()
                    },
                )
                .await?;
                return Err(error);
            }
        }
        item = artifact(&app, id).await?;
        lease = tokio::sync::OwnedRwLockWriteGuard::downgrade(write);
    }
    let descriptor = FileDescriptor {
        path: item.path(&app),
        modified: httpdate::fmt_http_date(
            std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(item.downloaded_at.unwrap_or(0).max(0) as u64),
        ),
        etag: format!(
            "\"{}\"",
            item.body_sha256
                .as_deref()
                .ok_or_else(|| Error::upstream("Missing artifact body hash"))?
        ),
    };
    cached_response(
        app.clone(),
        item,
        headers,
        method,
        user_id,
        lease,
        descriptor,
    )
    .await
}

pub(crate) struct FileDescriptor {
    pub path: PathBuf,
    pub etag: String,
    pub modified: String,
}

pub(crate) async fn cached_response(
    app: Arc<App>,
    item: Artifact,
    headers: HeaderMap,
    method: Method,
    user_id: Option<String>,
    lease: OwnedRwLockReadGuard<()>,
    descriptor: FileDescriptor,
) -> Result<Response> {
    crate::osv::ensure_allowed(&app, &item.id).await?;
    crate::release_age::ensure_allowed(&app, &app.snapshot().await, &item).await?;
    let FileDescriptor {
        path,
        etag,
        modified,
    } = descriptor;
    let unchanged = matches_etag(&headers, &etag)
        || !headers.contains_key("if-none-match")
            && headers
                .get("if-modified-since")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| httpdate::parse_http_date(s).ok())
                .is_some_and(|date| date >= httpdate::parse_http_date(&modified).unwrap());
    let range = if method != Method::GET
        || unchanged
        || headers
            .get("if-range")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v != etag && v != modified)
    {
        None
    } else {
        match byte_range(&headers, item.size as u64) {
            Ok(range) => range,
            Err(error) => {
                let mut result = error.into_response();
                result.headers_mut().insert(
                    "content-range",
                    format!("bytes */{}", item.size).parse().unwrap(),
                );
                return Ok(result);
            }
        }
    };
    let (start, end) = range.unwrap_or((0, (item.size as u64).saturating_sub(1)));
    let length = if item.size == 0 { 0 } else { end - start + 1 };
    let body = if method == Method::HEAD || unchanged {
        Body::empty()
    } else {
        let mut file = tokio::fs::File::open(path).await?;
        file.seek(std::io::SeekFrom::Start(start)).await?;
        let mut delivery = Delivery {
            app: app.clone(),
            package_id: item.package_id.clone(),
            bytes: 0,
            user_id,
            _lease: lease,
        };
        Body::from_stream(ReaderStream::new(file.take(length)).map_ok(move |chunk| {
            delivery.record(chunk.len());
            chunk
        }))
    };
    let mut response = Response::new(body);
    *response.status_mut() = if unchanged {
        StatusCode::NOT_MODIFIED
    } else if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    if !unchanged {
        response
            .headers_mut()
            .insert("content-length", length.into());
    }
    if range.is_some() && !unchanged {
        response.headers_mut().insert(
            "content-range",
            format!("bytes {start}-{end}/{}", item.size)
                .parse()
                .unwrap(),
        );
    }
    response.headers_mut().insert(
        "content-type",
        item.content_type
            .as_deref()
            .unwrap_or("application/octet-stream")
            .parse()
            .unwrap_or_else(|_| "application/octet-stream".parse().unwrap()),
    );
    response
        .headers_mut()
        .insert("accept-ranges", "bytes".parse().unwrap());
    response.headers_mut().insert("etag", etag.parse().unwrap());
    response
        .headers_mut()
        .insert("last-modified", modified.parse().unwrap());
    response
        .headers_mut()
        .insert("cache-control", "no-cache".parse().unwrap());
    Ok(response)
}
pub async fn evict(app: &App, id: &str, expired_only: bool) -> Result<bool> {
    let _lock = app.artifact_lock(id).write_owned().await;
    let item = artifact(app, id).await?;
    if expired_only && item.valid(&app.snapshot().await, app.now()) {
        return Ok(false);
    }
    evict_body(app, &item).await?;
    Ok(true)
}

pub(crate) async fn evict_if_blocked(app: &App, id: &str) -> Result<()> {
    let _lock = app.artifact_lock(id).write_owned().await;
    let item = artifact(app, id).await?;
    if item.downloaded_at.is_some() && crate::osv::block(app, id).await?.is_some() {
        evict_body(app, &item).await?;
    }
    Ok(())
}

async fn evict_body(app: &App, item: &Artifact) -> Result<()> {
    if crate::config::is_distro(&item.registry) {
        if let Some(path) = crate::registries::distro::evicted_path(app, &item.id).await? {
            remove_body(path).await?;
        }
    } else {
        evict_language_body(app, item).await?;
    }
    Ok(())
}

pub(crate) const CLEAR_ARTIFACT_BODY: &str =
    "UPDATE artifacts SET downloaded_at=NULL,size=0,content_type=NULL WHERE id=?";

async fn evict_language_body(app: &App, item: &Artifact) -> Result<()> {
    let mut tx = app.db.begin().await?;
    sqlx::query(CLEAR_ARTIFACT_BODY)
        .bind(&item.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE artifact_integrity SET body_sha256=NULL WHERE artifact_id=?")
        .bind(&item.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    remove_body(item.path(app)).await
}

async fn remove_body(path: PathBuf) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn startup(db: &sqlx::SqlitePool, dir: &std::path::Path) -> anyhow::Result<()> {
    let folder = dir.join("artifacts");
    let live: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT id FROM artifacts WHERE downloaded_at IS NOT NULL AND registry IN ('pypi','npm','cargo','go')",
    ).fetch_all(db).await?.into_iter().collect();
    for id in &live {
        if !folder.join(id).is_file() {
            let mut tx = db.begin().await?;
            sqlx::query(CLEAR_ARTIFACT_BODY)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE artifact_integrity SET body_sha256=NULL WHERE artifact_id=?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
    }
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && !live.contains(&*entry.file_name().to_string_lossy()) {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub async fn cleanup(app: &App) -> Result<()> {
    let _maintenance = app.maintenance.read().await;
    for row in sqlx::query(&format!(
        "{ARTIFACT_SELECT} WHERE a.downloaded_at IS NOT NULL"
    ))
    .fetch_all(&app.db)
    .await?
    {
        let item = Artifact::from_row(row)?;
        if !item.valid(&app.snapshot().await, app.now()) {
            evict(app, &item.id, true).await?;
        }
    }
    let lifetime = app
        .runtime
        .read()
        .await
        .settings
        .admin_session_lifetime_seconds;
    sqlx::query("DELETE FROM sessions WHERE created_at<=?")
        .bind(app.now().saturating_sub(lifetime as i64))
        .execute(&app.db)
        .await?;
    let lifetime = app.snapshot().await.settings.user_session_lifetime_seconds;
    sqlx::query("DELETE FROM user_sessions WHERE created_at<=?")
        .bind(app.now().saturating_sub(lifetime as i64))
        .execute(&app.db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod metadata_tests {
    use super::validate_metadata;

    #[test]
    fn cargo_config_is_json_regardless_of_content_type() {
        let url = "https://example.test/nested/index/config.json?token=example";
        for content_type in [
            "application/octet-stream",
            "application/json",
            "text/plain",
            "",
        ] {
            assert!(
                validate_metadata(
                    "cargo",
                    url,
                    content_type,
                    b"{\n  \"dl\": \"https://example.test/crates\"\n}\n"
                )
                .is_ok()
            );
            for invalid in [b"{\n invalid\n}".as_slice(), b"{}\n{}\n"] {
                assert!(validate_metadata("cargo", url, content_type, invalid).is_err());
            }
        }
    }

    #[test]
    fn cargo_index_is_json_lines_regardless_of_content_type() {
        let url = "https://example.test/nested/index/de/mo/demo";
        for content_type in [
            "application/octet-stream",
            "application/json",
            "text/plain",
            "",
        ] {
            assert!(
                validate_metadata(
                    "cargo",
                    url,
                    content_type,
                    concat!(
                        "{\"name\":\"demo\",\"vers\":\"1.0.0\",\"cksum\":\"",
                        "0000000000000000000000000000000000000000000000000000000000000000\"}\n",
                        "{\"name\":\"demo\",\"vers\":\"2.0.0\",\"cksum\":\"",
                        "0000000000000000000000000000000000000000000000000000000000000000\"}\n",
                    )
                    .as_bytes()
                )
                .is_ok()
            );
            for invalid in [
                b"{}\ninvalid\n".as_slice(),
                b"{\n  \"vers\": \"1.0.0\"\n}",
                b"\xff",
            ] {
                assert!(validate_metadata("cargo", url, content_type, invalid).is_err());
            }
        }
    }
}
