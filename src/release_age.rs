use crate::{
    App,
    app::Runtime,
    cache::{self, Artifact, NpmIntegrity},
    config::is_distro,
    error::{Error, Result},
};
use axum::http::StatusCode;
use std::collections::BTreeMap;

const DAY: i64 = 86_400;

pub(crate) fn timestamp(value: Option<&str>) -> Option<i64> {
    let time = chrono::DateTime::parse_from_rfc3339(value?).ok()?;
    // Round up because the policy clock has whole-second precision.
    let seconds = time.timestamp() + i64::from(time.timestamp_subsec_nanos() != 0);
    (seconds > 0).then_some(seconds)
}

pub(crate) fn is_distro_package_path(registry: &str, path: &str) -> bool {
    if registry == "alpine" {
        path.ends_with(".apk")
    } else {
        path.starts_with("pool/")
    }
}

pub(crate) struct Release<'a> {
    pub registry: &'a str,
    pub upstream: &'a str,
    pub name: &'a str,
    pub version: &'a str,
    pub filename: &'a str,
    pub checksums: &'a BTreeMap<String, String>,
    pub npm_integrity: Option<&'a NpmIntegrity>,
}

impl Release<'_> {
    fn key(&self) -> String {
        crate::auth::digest(
            &serde_json::to_string(&(
                self.registry,
                self.upstream,
                self.name,
                self.version,
                self.filename,
                self.checksums,
                self.npm_integrity,
            ))
            .expect("release identity is serializable"),
        )
    }
}

pub(crate) async fn eligible_at(
    app: &App,
    runtime: &Runtime,
    release: Release<'_>,
    observed_at: Option<i64>,
    published_at: Option<i64>,
) -> Result<Option<i64>> {
    let config = &runtime.settings.registries[release.registry];
    if config.minimum_release_age_days == 0 {
        return Ok(None);
    }
    let now = app.now();
    let key = release.key();
    let earliest_observation = observed_at.unwrap_or(now).min(now);
    let existing = sqlx::query_as::<_, (i64, Option<i64>)>(
        "SELECT first_seen,published_at FROM release_observations WHERE key=?",
    )
    .bind(&key)
    .fetch_optional(&app.db)
    .await?;
    let (first_seen, published_at) = if let Some((first, published)) = existing
        && first <= earliest_observation
        && published_at.is_none_or(|incoming| published.is_some_and(|at| at >= incoming))
    {
        (first, published)
    } else {
        sqlx::query_as(
            "INSERT INTO release_observations(key,first_seen,published_at) VALUES(?,?,?)
             ON CONFLICT(key) DO UPDATE SET
               first_seen=MIN(release_observations.first_seen,excluded.first_seen),
               published_at=CASE
                 WHEN excluded.published_at IS NULL THEN release_observations.published_at
                 WHEN release_observations.published_at IS NULL THEN excluded.published_at
                 ELSE MAX(release_observations.published_at,excluded.published_at) END
             RETURNING first_seen,published_at",
        )
        .bind(&key)
        .bind(earliest_observation)
        .bind(published_at)
        .fetch_one(&app.db)
        .await?
    };
    let coordinate = if is_distro(release.registry) {
        release.name.to_owned()
    } else {
        format!("{}@{}", release.name, release.version)
    };
    if config.release_age_exceptions.contains(&coordinate) {
        return Ok(None);
    }
    let allowed_at = published_at
        .unwrap_or(first_seen)
        .saturating_add(i64::from(config.minimum_release_age_days) * DAY);
    Ok((now < allowed_at).then_some(allowed_at))
}

pub(crate) async fn observe_artifact(
    app: &App,
    runtime: &Runtime,
    artifact: &Artifact,
    name: &str,
    published_at: Option<i64>,
) -> Result<Option<i64>> {
    eligible_at(
        app,
        runtime,
        Release {
            registry: &artifact.registry,
            upstream: &artifact.upstream_identity,
            name,
            version: &artifact.version,
            filename: if artifact.registry == "go" {
                ""
            } else {
                &artifact.filename
            },
            checksums: &artifact.checksums,
            npm_integrity: artifact.npm_integrity.as_ref(),
        },
        artifact.downloaded_at,
        published_at,
    )
    .await
}

pub(crate) async fn ensure_allowed(
    app: &App,
    runtime: &Runtime,
    artifact: &Artifact,
) -> Result<()> {
    if runtime.settings.registries[&artifact.registry].minimum_release_age_days == 0 {
        return Ok(());
    }
    if is_distro(&artifact.registry) && artifact.is_sidecar {
        return Ok(());
    }
    let name: String = sqlx::query_scalar("SELECT name FROM packages WHERE id=?")
        .bind(&artifact.package_id)
        .fetch_one(&app.db)
        .await?;
    if is_distro(&artifact.registry) && !is_distro_package_path(&artifact.registry, &name) {
        return Ok(());
    }
    // PEP 658 metadata shares the hold of its exact distribution file.
    let parent = if artifact.registry == "pypi" && artifact.is_sidecar {
        let filename = artifact
            .filename
            .strip_suffix(".metadata")
            .ok_or_else(Error::not_found)?;
        let id: String = sqlx::query_scalar(
            "SELECT id FROM artifacts WHERE package_id=? AND upstream_identity=?
             AND version=? AND filename=? AND is_sidecar=0",
        )
        .bind(&artifact.package_id)
        .bind(&artifact.upstream_identity)
        .bind(&artifact.version)
        .bind(filename)
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(Error::not_found)?;
        Some(cache::artifact(app, &id).await?)
    } else {
        None
    };
    if let Some(allowed_at) = observe_artifact(
        app,
        runtime,
        parent.as_ref().unwrap_or(artifact),
        &name,
        None,
    )
    .await?
    {
        let allowed_at = chrono::DateTime::from_timestamp(allowed_at, 0)
            .map_or_else(|| allowed_at.to_string(), |time| time.to_rfc3339());
        return Err(Error(
            StatusCode::FORBIDDEN,
            format!("Package is subject to the release age hold until {allowed_at}"),
        ));
    }
    Ok(())
}
