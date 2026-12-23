use super::{artifact_link, encode, join};
use crate::{
    App,
    app::Runtime,
    cache::{self, Artifact, ArtifactInput},
    error::{Error, Result},
    release_age,
};
use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

const INSTALL_JSON: &str = "application/vnd.npm.install-v1+json";

pub async fn metadata(
    State(app): State<Arc<App>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    method: Method,
    identity: Option<axum::Extension<crate::auth::MirrorIdentity>>,
) -> Result<Response> {
    let path = percent_encoding::percent_decode_str(uri.path().strip_prefix("/npm/").unwrap_or(""))
        .decode_utf8()
        .map_err(|_| Error::bad("Invalid package encoding"))?;
    if path == "-/ping" {
        return Ok(cache::metadata_response(
            b"{}".to_vec(),
            "application/json",
            &headers,
            &method,
        ));
    }
    let segments: Vec<&str> = path.split('/').collect();
    let (name, tail) = if path.starts_with('@') {
        if segments.len() < 2 || segments[0].len() < 2 || segments[1].is_empty() {
            return Err(Error::not_found());
        }
        (format!("{}/{}", segments[0], segments[1]), &segments[2..])
    } else {
        (segments[0].to_owned(), &segments[1..])
    };
    if name.is_empty()
        || name.len() > 214
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@/._-~".contains(&b))
    {
        return Err(Error::bad("Invalid npm package name"));
    }
    let version = match tail {
        ["-", filename] => {
            return download(
                app,
                &name,
                filename,
                headers,
                method,
                identity.map(|identity| identity.0.0),
            )
            .await;
        }
        [] => None,
        [version] => Some(*version),
        _ => return Err(Error::not_found()),
    };
    let _maintenance = app.maintenance.read().await;
    let _project = app
        .artifact_lock(&format!("npm-package:{name}"))
        .write_owned()
        .await;
    let runtime = app.snapshot().await;
    let accept = if headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.contains("application/vnd.npm.install-v1+json"))
    {
        INSTALL_JSON
    } else {
        "application/json"
    };
    let mut document = package_document(&app, &runtime, &name, accept, false).await?;
    let versions = std::mem::take(document["versions"].as_object_mut().unwrap());
    let mut visible = serde_json::Map::new();
    let mut held = HashSet::new();
    for (version, mut data) in versions {
        let dist = data
            .get_mut("dist")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| Error::upstream("Missing npm distribution"))?;
        let filename = format!("{}-{version}.tgz", name.rsplit('/').next().unwrap());
        let item = register_dist(&app, &runtime, &name, &version, &filename, dist).await?;
        let published = release_age::timestamp(document["time"][&version].as_str());
        if release_age::observe_artifact(&app, &runtime, &item, &name, published)
            .await?
            .is_some()
        {
            held.insert(version);
            continue;
        }
        dist.insert("tarball".into(), json!(artifact_link(&runtime, &item)));
        visible.insert(version, data);
    }
    if !held.is_empty() {
        if let Some(tags) = document.get_mut("dist-tags").and_then(Value::as_object_mut) {
            let held_latest = tags
                .get("latest")
                .and_then(Value::as_str)
                .filter(|version| held.contains(*version))
                .and_then(|version| semver::Version::parse(version).ok());
            tags.retain(|_, version| version.as_str().is_none_or(|v| !held.contains(v)));
            if let Some(held_latest) = held_latest
                && let Some((latest, _)) = visible
                    .keys()
                    .filter_map(|version| {
                        semver::Version::parse(version)
                            .ok()
                            .map(|parsed| (version, parsed))
                    })
                    .filter(|(_, version)| {
                        version.pre.is_empty() && version.cmp_precedence(&held_latest).is_lt()
                    })
                    .max_by(|(_, a), (_, b)| a.cmp_precedence(b))
            {
                tags.insert("latest".into(), json!(latest));
            }
        }
        if let Some(times) = document.get_mut("time").and_then(Value::as_object_mut) {
            for version in held {
                times.remove(&version);
            }
        }
    }
    document["versions"] = Value::Object(visible);
    app.package("npm", &name).await?;
    if let Some(version) = version {
        let resolved = document
            .get("dist-tags")
            .and_then(|tags| tags.get(version))
            .and_then(Value::as_str)
            .unwrap_or(version);
        let data = document["versions"]
            .get(resolved)
            .ok_or_else(Error::not_found)?;
        return Ok(cache::metadata_response(
            serde_json::to_vec(data).unwrap(),
            "application/json",
            &headers,
            &method,
        ));
    }
    Ok(cache::metadata_response(
        serde_json::to_vec(&document).unwrap(),
        accept,
        &headers,
        &method,
    ))
}

async fn register_dist(
    app: &App,
    runtime: &Runtime,
    name: &str,
    version: &str,
    filename: &str,
    dist: &serde_json::Map<String, Value>,
) -> Result<Artifact> {
    let (input, integrity) = distribution(name, version, filename, dist)?;
    cache::register_with_integrity(app, runtime, input, integrity).await
}

fn distribution<'a>(
    name: &'a str,
    version: &'a str,
    filename: &'a str,
    dist: &'a serde_json::Map<String, Value>,
) -> Result<(ArtifactInput<'a>, Option<cache::NpmIntegrity>)> {
    let tarball = dist
        .get("tarball")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::upstream("Missing npm tarball"))?;
    let integrity = dist
        .get("integrity")
        .and_then(Value::as_str)
        .and_then(cache::npm_integrity);
    let checksums = dist
        .get("shasum")
        .and_then(Value::as_str)
        .map(|hash| BTreeMap::from([("sha1".into(), hash.into())]))
        .unwrap_or_default();
    Ok((
        ArtifactInput {
            registry: "npm",
            package: name,
            version,
            filename,
            url: tarball,
            checksums,
            sidecar: false,
        },
        integrity,
    ))
}

async fn package_document(
    app: &App,
    runtime: &Runtime,
    name: &str,
    accept: &str,
    force: bool,
) -> Result<Value> {
    let accept = if runtime.settings.registries["npm"].minimum_release_age_days > 0 {
        "application/json"
    } else {
        accept
    };
    let url = join(
        &runtime.settings.registries["npm"].upstream_url,
        &encode(name),
    );
    cache::metadata_with(app, runtime, "npm", &url, accept, force, |bytes, _, _| {
        let document: Value = serde_json::from_slice(bytes)
            .map_err(|_| Error::upstream("Invalid upstream JSON metadata"))?;
        let versions = document["versions"]
            .as_object()
            .ok_or_else(|| Error::upstream("Missing npm versions"))?;
        for (version, data) in versions {
            let dist = data["dist"]
                .as_object()
                .ok_or_else(|| Error::upstream("Missing npm distribution"))?;
            let filename = format!("{}-{version}.tgz", name.rsplit('/').next().unwrap());
            let (input, _) = distribution(name, version, &filename, dist)?;
            cache::validate_artifact(runtime, &input)?;
        }
        Ok(document)
    })
    .await
}

pub(crate) async fn download(
    app: Arc<App>,
    name: &str,
    filename: &str,
    headers: HeaderMap,
    method: Method,
    user_id: Option<String>,
) -> Result<Response> {
    let version = filename
        .strip_prefix(name.rsplit('/').next().unwrap())
        .and_then(|suffix| suffix.strip_prefix('-'))
        .and_then(|suffix| suffix.strip_suffix(".tgz"))
        .filter(|version| {
            !version.is_empty()
                && version.len() <= 128
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        })
        .ok_or_else(Error::not_found)?;
    let id = {
        let _maintenance = app.maintenance.read().await;
        let _project = app
            .artifact_lock(&format!("npm-package:{name}"))
            .write_owned()
            .await;
        let runtime = app.snapshot().await;
        // Use the same artifact as rewritten metadata URLs, including for offline installs.
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT a.id FROM artifacts a JOIN packages p ON p.id=a.package_id \
             WHERE a.registry='npm' AND a.upstream_identity=? AND p.name=? \
             AND a.version=? AND a.filename=? AND a.is_sidecar=0",
        )
        .bind(&runtime.settings.registries["npm"].upstream_url)
        .bind(name)
        .bind(version)
        .bind(filename)
        .fetch_optional(&app.db)
        .await?;
        if let Some(id) = existing {
            id
        } else {
            resolve_tarball(&app, &runtime, name, version, filename, false)
                .await?
                .id
        }
    };
    serve_tarball(app, &id, filename, headers, method, user_id).await
}

async fn resolve_tarball(
    app: &App,
    runtime: &Runtime,
    name: &str,
    version: &str,
    filename: &str,
    force: bool,
) -> Result<Artifact> {
    let document = package_document(app, runtime, name, INSTALL_JSON, force).await?;
    let dist = document["versions"]
        .get(version)
        .ok_or_else(Error::not_found)?["dist"]
        .as_object()
        .unwrap();
    let item = register_dist(app, runtime, name, version, filename, dist).await?;
    let published = release_age::timestamp(document["time"][version].as_str());
    release_age::observe_artifact(app, runtime, &item, name, published).await?;
    Ok(item)
}

pub(crate) async fn serve_tarball(
    app: Arc<App>,
    id: &str,
    filename: &str,
    headers: HeaderMap,
    method: Method,
    user_id: Option<String>,
) -> Result<Response> {
    let item = cache::artifact(&app, id).await?;
    if item.registry != "npm" || item.filename != filename {
        return Err(Error::not_found());
    }
    let target = ("npm", id, Some(filename));
    let result = cache::serve_attempt(
        app.clone(),
        target,
        headers.clone(),
        method.clone(),
        user_id.clone(),
        true,
    )
    .await;
    let refresh = match &result {
        Ok(response) => cache::artifact_url_rejected(response.status()),
        Err(error) => {
            cache::artifact_url_rejected(error.0)
                && (error.0 == StatusCode::NOT_FOUND
                    || error.1 == "Upstream artifact request failed")
        }
    };
    if refresh && refresh_tarball(&app, &item).await? {
        return cache::serve_attempt(app, target, headers, method, user_id, false)
            .await
            .map_err(tarball_error);
    }
    result.map_err(tarball_error)
}

fn tarball_error(error: Error) -> Error {
    if error.1 == "Upstream artifact request failed" {
        Error::upstream(error.1)
    } else {
        error
    }
}

async fn refresh_tarball(app: &App, failed: &Artifact) -> Result<bool> {
    let _maintenance = app.maintenance.read().await;
    let name: String = sqlx::query_scalar("SELECT name FROM packages WHERE id=?")
        .bind(&failed.package_id)
        .fetch_one(&app.db)
        .await?;
    let _project = app
        .artifact_lock(&format!("npm-package:{name}"))
        .write_owned()
        .await;
    let runtime = app.snapshot().await;
    if failed.upstream_identity != runtime.settings.registries["npm"].upstream_url {
        return Ok(false);
    }
    let current = cache::artifact(app, &failed.id).await?;
    if current.url != failed.url {
        return Ok(true);
    }
    match resolve_tarball(
        app,
        &runtime,
        &name,
        &failed.version,
        &failed.filename,
        true,
    )
    .await
    {
        Ok(refreshed) => Ok(refreshed.url != failed.url),
        Err(error) if !error.0.is_server_error() || error.0 == StatusCode::BAD_GATEWAY => Ok(false),
        Err(error) => Err(error),
    }
}

pub async fn audit(
    State(app): State<Arc<App>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    let runtime = app.snapshot().await;
    let mut forwarded = HeaderMap::new();
    for name in ["content-type", "content-encoding", "accept"] {
        if let Some(value) = headers.get(name) {
            forwarded.insert(name, value.clone());
        }
    }
    let url = join(
        &runtime.settings.registries["npm"].upstream_url,
        uri.path().strip_prefix("/npm/").unwrap(),
    );
    let response =
        cache::upstream(&runtime, "npm", Method::POST, &url, forwarded, Some(body)).await?;
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .cloned()
        .unwrap_or_else(|| "application/json".parse().unwrap());
    let bytes = response
        .bytes()
        .await
        .map_err(|_| Error::upstream("Interrupted audit response"))?;
    let mut result = Response::new(Body::from(bytes));
    *result.status_mut() = status;
    result.headers_mut().insert("content-type", content_type);
    Ok(result)
}
pub async fn root() -> (StatusCode, axum::Json<Value>) {
    (
        StatusCode::OK,
        axum::Json(json!({"name":"Speculum","read_only":true})),
    )
}
