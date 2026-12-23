use super::join;
use crate::{
    App,
    cache::{self, ArtifactInput},
    error::{Error, Result},
    release_age::{self, Release},
};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, Method},
    response::Response,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

fn index_path(name: &str) -> Result<String> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(Error::bad("Invalid crate name"));
    }
    let name = name.to_ascii_lowercase();
    Ok(match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    })
}
pub async fn config(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    method: Method,
) -> Result<Response> {
    let runtime = app.snapshot().await;
    Ok(cache::metadata_response(serde_json::to_vec(&json!({"dl":format!("{}/cargo/crates/{{crate}}/{{version}}/download",runtime.settings.public_base_url.trim_end_matches('/')),"auth-required":runtime.settings.registries["cargo"].auth_required})).unwrap(),"application/json",&headers,&method))
}
pub async fn index(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    headers: HeaderMap,
    method: Method,
) -> Result<Response> {
    let name = path.rsplit('/').next().ok_or_else(Error::not_found)?;
    if path != index_path(name)? {
        return Err(Error::not_found());
    }
    let _maintenance = app.maintenance.read().await;
    let runtime = app.snapshot().await;
    let (bytes, _) = cache::metadata(
        &app,
        &runtime,
        "cargo",
        &join(&runtime.settings.registries["cargo"].upstream_url, &path),
        "text/plain",
    )
    .await?;
    let bytes = if runtime.settings.registries["cargo"].minimum_release_age_days > 0 {
        eligible_index(&app, &runtime, name, &bytes).await?
    } else {
        bytes
    };
    app.package("cargo", name).await?;
    Ok(cache::metadata_response(
        bytes,
        "text/plain",
        &headers,
        &method,
    ))
}

async fn eligible_index(
    app: &App,
    runtime: &crate::app::Runtime,
    name: &str,
    bytes: &[u8],
) -> Result<Vec<u8>> {
    let upstream = &runtime.settings.registries["cargo"].upstream_url;
    let index = std::str::from_utf8(bytes).map_err(|_| Error::upstream("Invalid crate index"))?;
    let mut visible = Vec::with_capacity(bytes.len());
    for line in index.split_inclusive('\n') {
        if line.trim().is_empty() {
            visible.extend_from_slice(line.as_bytes());
            continue;
        }
        let entry: Value =
            serde_json::from_str(line).map_err(|_| Error::upstream("Invalid crate index entry"))?;
        let version = entry["vers"]
            .as_str()
            .ok_or_else(|| Error::upstream("Missing crate version"))?;
        let checksum = entry["cksum"]
            .as_str()
            .ok_or_else(|| Error::upstream("Missing crate checksum"))?;
        let download_name = entry["name"].as_str().unwrap_or(name);
        let filename = format!("{download_name}-{version}.crate");
        let checksums = BTreeMap::from([("sha256".into(), checksum.into())]);
        let published = release_age::timestamp(entry["pubtime"].as_str());
        let observed_at = if published.is_none() {
            sqlx::query_scalar("SELECT downloaded_at FROM artifacts WHERE key=? AND checksums=? AND downloaded_at IS NOT NULL")
                .bind(cache::artifact_key("cargo", upstream, name, version, &filename))
                .bind(serde_json::to_string(&checksums).unwrap())
                .fetch_optional(&app.db)
                .await?
        } else {
            None
        };
        let release = Release {
            registry: "cargo",
            upstream,
            name,
            version,
            filename: &filename,
            checksums: &checksums,
            npm_integrity: None,
        };
        if release_age::eligible_at(app, runtime, release, observed_at, published)
            .await?
            .is_none()
        {
            visible.extend_from_slice(line.as_bytes());
        }
    }
    Ok(visible)
}

pub async fn download(
    State(app): State<Arc<App>>,
    Path((name, version)): Path<(String, String)>,
    headers: HeaderMap,
    method: Method,
    identity: Option<axum::Extension<crate::auth::MirrorIdentity>>,
) -> Result<Response> {
    let path = index_path(&name)?;
    if version.is_empty()
        || version.len() > 128
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
    {
        return Err(Error::bad("Invalid crate version"));
    }
    let maintenance = app.maintenance.read().await;
    let project = app
        .artifact_lock(&format!("cargo-project:{path}"))
        .write_owned()
        .await;
    let runtime = app.snapshot().await;
    let (bytes, _) = cache::metadata(
        &app,
        &runtime,
        "cargo",
        &join(&runtime.settings.registries["cargo"].upstream_url, &path),
        "text/plain",
    )
    .await?;
    let entry = std::str::from_utf8(&bytes)
        .map_err(|_| Error::upstream("Invalid crate index"))?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|row| row["vers"].as_str() == Some(&version))
        .ok_or_else(Error::not_found)?;
    let template = cache::metadata_with(
        &app,
        &runtime,
        "cargo",
        &join(
            &runtime.settings.registries["cargo"].upstream_url,
            "config.json",
        ),
        "application/json",
        false,
        |bytes, _, _| {
            let document: Value = serde_json::from_slice(bytes)
                .map_err(|_| Error::upstream("Invalid upstream Cargo config"))?;
            let template = document["dl"]
                .as_str()
                .ok_or_else(|| Error::upstream("Missing Cargo download URL"))?;
            cache::validate_url(&runtime, "cargo", template)?;
            Ok(template.to_owned())
        },
    )
    .await?;
    let checksum = entry["cksum"]
        .as_str()
        .ok_or_else(|| Error::upstream("Missing crate checksum"))?;
    let download_name = entry["name"].as_str().unwrap_or(&name);
    let canonical_path = index_path(download_name)?;
    let lower_prefix = canonical_path.rsplit_once('/').unwrap().0;
    let prefix = match download_name.len() {
        1 => "1".into(),
        2 => "2".into(),
        3 => format!("3/{}", &download_name[..1]),
        _ => format!("{}/{}", &download_name[..2], &download_name[2..4]),
    };
    let url = if template.contains('{') {
        template
            .replace("{crate}", download_name)
            .replace("{version}", &version)
            .replace("{prefix}", &prefix)
            .replace("{lowerprefix}", lower_prefix)
            .replace("{sha256-checksum}", checksum)
    } else {
        format!(
            "{}/{download_name}/{version}/download",
            template.trim_end_matches('/')
        )
    };
    let item = cache::register(
        &app,
        &runtime,
        ArtifactInput {
            registry: "cargo",
            package: &name.to_ascii_lowercase(),
            version: &version,
            filename: &format!("{download_name}-{version}.crate"),
            url: &url,
            checksums: BTreeMap::from([("sha256".into(), checksum.into())]),
            sidecar: false,
        },
    )
    .await?;
    release_age::observe_artifact(
        &app,
        &runtime,
        &item,
        &name.to_ascii_lowercase(),
        release_age::timestamp(entry["pubtime"].as_str()),
    )
    .await?;
    drop(project);
    drop(maintenance);
    cache::serve(
        app,
        "cargo",
        &item.id,
        None,
        headers,
        method,
        identity.map(|identity| identity.0.0),
    )
    .await
}
