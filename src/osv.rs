use crate::{
    App,
    app::Runtime,
    cache::Artifact,
    error::{Error, Result},
    registries::{distro, pypi},
};
use axum::http::StatusCode;
use futures_util::{StreamExt, stream};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};

mod inventory;
pub(crate) use inventory::block;
pub(crate) use inventory::package_security;

const QUERY_URL: &str = "https://api.osv.dev/v1/query";
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn query_url() -> anyhow::Result<Url> {
    let value = match std::env::var("SPECULUM_OSV_QUERY_URL") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => QUERY_URL.to_owned(),
        Err(error) => return Err(error.into()),
    };
    let url = Url::parse(&value).ok().filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
    });
    url.ok_or_else(|| anyhow::anyhow!("Invalid SPECULUM_OSV_QUERY_URL"))
}

#[derive(Serialize)]
struct Package<'a> {
    ecosystem: &'a str,
    name: &'a str,
}

#[derive(Serialize)]
struct Query<'a> {
    package: Package<'a>,
    version: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_token: Option<String>,
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    vulns: Vec<Advisory>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct Advisory {
    id: String,
    withdrawn: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    severity: Vec<Rating>,
    #[serde(default)]
    database_specific: serde_json::Value,
    #[serde(default)]
    affected: Vec<Affected>,
}

#[derive(Deserialize)]
struct Rating {
    #[serde(rename = "type")]
    kind: String,
    score: String,
}

#[derive(Deserialize)]
struct Affected {
    package: Option<AffectedPackage>,
    #[serde(default)]
    severity: Vec<Rating>,
}

#[derive(Deserialize)]
struct AffectedPackage {
    ecosystem: String,
    name: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Identity {
    pub ecosystem: String,
    pub name: String,
    pub version: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Finding {
    id: String,
    advisory: String,
    severity: u8,
}

impl Advisory {
    fn finding(&self, query: &Query<'_>) -> Finding {
        let scores = self.severity.iter().chain(
            self.affected
                .iter()
                .filter(|entry| {
                    entry.package.as_ref().is_some_and(|package| {
                        package.ecosystem == query.package.ecosystem
                            && package.name == query.package.name
                    })
                })
                .flat_map(|entry| &entry.severity),
        );
        let severity = scores.filter_map(rating_severity).max().unwrap_or_else(|| {
            severity_label(
                self.database_specific["severity"]
                    .as_str()
                    .unwrap_or_default(),
            )
        });
        let id = self
            .aliases
            .iter()
            .chain(std::iter::once(&self.id))
            .filter(|id| id.starts_with("CVE-"))
            .min()
            .unwrap_or(&self.id);
        Finding {
            id: id.clone(),
            advisory: self.id.clone(),
            severity,
        }
    }
}

fn severity_label(label: &str) -> u8 {
    match label.to_ascii_lowercase().as_str() {
        "critical" => 4,
        "high" => 3,
        "medium" | "moderate" => 2,
        "low" => 1,
        _ => 0,
    }
}

fn rating_severity(rating: &Rating) -> Option<u8> {
    if rating.kind == "Ubuntu" {
        return Some(severity_label(&rating.score));
    }
    if !matches!(rating.kind.as_str(), "CVSS_V2" | "CVSS_V3" | "CVSS_V4") {
        return None;
    }
    let vector: polycvss::Vector = rating.score.parse().ok()?;
    let score = f64::from(polycvss::Score::from(vector));
    Some(match score {
        score if score >= 9.0 && rating.kind != "CVSS_V2" => 4,
        score if score >= 7.0 => 3,
        score if score >= 4.0 => 2,
        score if score > 0.0 => 1,
        _ => 0,
    })
}

async fn identities(
    app: &App,
    runtime: &Runtime,
    artifact: &Artifact,
    fetch_indexes: bool,
) -> Result<Vec<Identity>> {
    if crate::config::is_distro(&artifact.registry) {
        if artifact.is_sidecar {
            return Ok(Vec::new());
        }
        let path: String =
            sqlx::query_scalar("SELECT relative_path FROM distro_resources WHERE artifact_id=?")
                .bind(&artifact.id)
                .fetch_one(&app.db)
                .await?;
        return Ok(distro::osv_identities(app, runtime, artifact, &path, fetch_indexes).await);
    }
    let ecosystem = match artifact.registry.as_str() {
        "npm" => "npm",
        "pypi" => "PyPI",
        "cargo" => "crates.io",
        "go" => "Go",
        _ => return Ok(Vec::new()),
    };
    let name: String = sqlx::query_scalar("SELECT name FROM packages WHERE id=?")
        .bind(&artifact.package_id)
        .fetch_one(&app.db)
        .await?;
    let version = if ecosystem == "PyPI" {
        let filename = if artifact.is_sidecar {
            artifact
                .filename
                .strip_suffix(".metadata")
                .unwrap_or(&artifact.filename)
        } else {
            &artifact.filename
        };
        pypi::distribution_version(&name, filename)
    } else {
        Some(artifact.version.as_str())
    };
    let Some(version) = version.filter(|version| !version.is_empty() && *version != "unknown")
    else {
        tracing::warn!(ecosystem, package=%name, filename=%artifact.filename, "Missing exact version for OSV check");
        return Err(Error::upstream(
            "Cannot determine exact package version for OSV check",
        ));
    };
    let version = version.to_owned();
    Ok(vec![Identity {
        ecosystem: ecosystem.into(),
        name,
        version,
    }])
}

pub(crate) async fn check(app: &App, runtime: &Runtime, artifact: &Artifact) -> Result<()> {
    let identities = identities(app, runtime, artifact, true).await?;
    inventory::link(app, &artifact.id, &identities).await?;
    let mut unavailable = false;
    for (id, identity) in inventory::linked(app, &artifact.id).await? {
        if !refresh(app, runtime, &artifact.registry, id, &identity).await? {
            unavailable = true;
        }
    }
    ensure_allowed(app, &artifact.id).await?;
    if unavailable && !crate::config::is_distro(&artifact.registry) {
        return Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Package security check unavailable".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn ensure_allowed(app: &App, artifact_id: &str) -> Result<()> {
    if let Some(advisory) = inventory::block(app, artifact_id).await? {
        return Err(Error(
            StatusCode::FORBIDDEN,
            format!("Package blocked by OSV malware advisory {advisory}"),
        ));
    }
    Ok(())
}

async fn refresh(
    app: &App,
    runtime: &Runtime,
    registry: &str,
    id: i64,
    identity: &Identity,
) -> Result<bool> {
    let _guard = app.artifact_lock(&format!("osv:{id}")).write_owned().await;
    let Identity {
        ecosystem,
        name,
        version,
    } = identity;
    let query = Query {
        package: Package { ecosystem, name },
        version,
        page_token: None,
    };
    let timeout = if crate::config::is_distro(registry) {
        Duration::from_secs(5)
    } else {
        QUERY_TIMEOUT
    };
    let client = runtime
        .osv_client
        .as_ref()
        .unwrap_or(&runtime.clients[registry]);
    let result = tokio::time::timeout(timeout, check_pages(client, &runtime.osv_query_url, query))
        .await
        .unwrap_or(Err("request timed out"));
    match result {
        Ok(report) => {
            inventory::save(app, id, report).await?;
            Ok(true)
        }
        Err(reason) => {
            tracing::warn!(
                ecosystem,
                package = name,
                version,
                reason,
                "OSV check failed"
            );
            Ok(false)
        }
    }
}

#[derive(Default)]
struct Report {
    malware: Option<String>,
    findings: BTreeMap<String, Finding>,
}

async fn check_pages(
    client: &Client,
    url: &Url,
    mut query: Query<'_>,
) -> std::result::Result<Report, &'static str> {
    let mut tokens = HashSet::new();
    let mut report = Report::default();
    loop {
        let response = client
            .post(url.clone())
            .json(&query)
            .send()
            .await
            .map_err(|_| "request failed")?;
        if response.status() != StatusCode::OK {
            return Err("unexpected HTTP status");
        }
        let page: Page = response.json().await.map_err(|_| "invalid response")?;
        for advisory in page.vulns {
            if advisory.withdrawn.is_some() {
                continue;
            }
            let id = &advisory.id;
            if id.starts_with("MAL-") {
                tracing::warn!(ecosystem=query.package.ecosystem, package=query.package.name, version=query.version, advisory=%id, "OSV malware advisory blocked download");
                report.malware.get_or_insert_with(|| id.clone());
            } else {
                tracing::warn!(ecosystem=query.package.ecosystem, package=query.package.name, version=query.version, advisory=%id, "OSV vulnerability advisory matched");
                let finding = advisory.finding(&query);
                if report
                    .findings
                    .get(&finding.id)
                    .is_none_or(|old| finding.severity > old.severity)
                {
                    report.findings.insert(finding.id.clone(), finding);
                }
            }
        }
        if report.malware.is_some() {
            return Ok(report);
        }
        let Some(token) = page.next_page_token.filter(|token| !token.is_empty()) else {
            return Ok(report);
        };
        if !tokens.insert(token.clone()) {
            return Err("repeated page token");
        }
        query.page_token = Some(token);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanStatus {
    #[default]
    Idle,
    Queued,
    Running,
    Completed,
    Incomplete,
    Failed,
}

#[derive(Default)]
pub(crate) struct ScanControl {
    status: Mutex<ScanStatus>,
    requested: Notify,
}

impl ScanControl {
    pub(crate) fn status(&self) -> ScanStatus {
        *self.status.lock().unwrap()
    }

    pub(crate) fn request(&self) -> ScanStatus {
        let mut status = self.status.lock().unwrap();
        if !matches!(*status, ScanStatus::Queued | ScanStatus::Running) {
            *status = ScanStatus::Queued;
            self.requested.notify_one();
        }
        *status
    }

    fn start(&self, scheduled: bool) -> bool {
        let mut status = self.status.lock().unwrap();
        if scheduled || *status == ScanStatus::Queued {
            *status = ScanStatus::Running;
            return true;
        }
        false
    }
}

pub async fn run_periodic_scans(app: Arc<App>) {
    let mut schedule = app.osv_interval.subscribe();
    let mut interval = *schedule.borrow_and_update();
    let mut next_scan = Instant::now();
    loop {
        if app
            .osv_scan
            .start(interval > 0 && Instant::now() >= next_scan)
        {
            let status = match scan_cached_with_status(&app).await {
                Ok(status) => status,
                Err(error) => {
                    tracing::warn!(error=%error.1, "Cached package OSV scan failed");
                    ScanStatus::Failed
                }
            };
            *app.osv_scan.status.lock().unwrap() = status;
            next_scan = Instant::now() + Duration::from_secs(interval);
        }
        tokio::select! {
            _ = tokio::time::sleep_until(next_scan), if interval > 0 => {},
            _ = app.osv_scan.requested.notified() => {},
            _ = schedule.changed() => {
                interval = *schedule.borrow_and_update();
                next_scan = Instant::now();
            },
        }
    }
}

pub async fn scan_cached(app: &App) -> Result<()> {
    scan_cached_with_status(app).await.map(|_| ())
}

async fn scan_cached_with_status(app: &App) -> Result<ScanStatus> {
    let runtime = app.snapshot().await;
    let mut status = ScanStatus::Completed;
    inventory::evict_blocked(app, None).await?;
    let artifacts: Vec<String> =
        sqlx::query_scalar("SELECT id FROM artifacts WHERE downloaded_at IS NOT NULL")
            .fetch_all(&app.db)
            .await?;
    for id in artifacts {
        let _maintenance = app.maintenance.read().await;
        let artifact = crate::cache::artifact(app, &id).await?;
        if artifact.downloaded_at.is_none() {
            continue;
        }
        let config = &runtime.settings.registries[&artifact.registry];
        let fetch_indexes = config.enabled && config.upstream_url == artifact.upstream_identity;
        match identities(app, &runtime, &artifact, fetch_indexes).await {
            Ok(identities) => inventory::link(app, &id, &identities).await?,
            Err(error) => {
                tracing::warn!(artifact_id=%id, error=%error.1, "Cached package OSV identity unavailable");
                status = ScanStatus::Incomplete;
            }
        }
    }
    let targets = inventory::scan_targets(app).await?;
    let mut scans = stream::iter(targets.into_iter().map(|(id, registry, identity)| {
        let runtime = &runtime;
        async move {
            let checked = refresh(app, runtime, &registry, id, &identity).await?;
            inventory::evict_blocked(app, Some(id)).await?;
            Ok::<_, Error>(checked)
        }
    }))
    .buffer_unordered(4);
    while let Some(result) = scans.next().await {
        match result {
            Ok(true) => {}
            Ok(false) => status = ScanStatus::Incomplete,
            Err(error) => {
                tracing::warn!(error=%error.1, "Unable to save cached package OSV result");
                status = ScanStatus::Incomplete;
            }
        }
    }
    Ok(status)
}
