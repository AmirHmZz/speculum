use super::{Finding, Identity, Report};
use crate::{
    App, cache,
    error::{Error, Result},
};
use serde::Serialize;
use std::collections::BTreeMap;

pub(super) async fn link(app: &App, artifact: &str, identities: &[Identity]) -> Result<()> {
    if identities.is_empty() {
        return Ok(());
    }
    let mut tx = app.db.begin().await?;
    for Identity {
        ecosystem,
        name,
        version,
    } in identities
    {
        sqlx::query("INSERT OR IGNORE INTO osv_versions(ecosystem,name,version) VALUES(?,?,?)")
            .bind(ecosystem)
            .bind(name)
            .bind(version)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT OR IGNORE INTO osv_artifacts(artifact_id,version_id)
                     SELECT ?,id FROM osv_versions WHERE ecosystem=? AND name=? AND version=?",
        )
        .bind(artifact)
        .bind(ecosystem)
        .bind(name)
        .bind(version)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(super) async fn linked(app: &App, artifact: &str) -> Result<Vec<(i64, Identity)>> {
    let rows = sqlx::query_as::<_, (i64, String, String, String)>(
        "SELECT v.id,v.ecosystem,v.name,v.version FROM osv_versions v
         JOIN osv_artifacts l ON l.version_id=v.id WHERE l.artifact_id=? ORDER BY v.id",
    )
    .bind(artifact)
    .fetch_all(&app.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, ecosystem, name, version)| {
            (
                id,
                Identity {
                    ecosystem,
                    name,
                    version,
                },
            )
        })
        .collect())
}

pub(crate) async fn block(app: &App, artifact: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT v.malware FROM osv_versions v JOIN osv_artifacts l ON l.version_id=v.id
         WHERE l.artifact_id=? AND v.malware IS NOT NULL ORDER BY v.malware LIMIT 1",
    )
    .bind(artifact)
    .fetch_optional(&app.db)
    .await?)
}

pub(super) async fn save(app: &App, id: i64, report: Report) -> Result<()> {
    let findings = report.findings.into_values().collect::<Vec<_>>();
    let findings = serde_json::to_string(&findings).map_err(anyhow::Error::from)?;
    sqlx::query("UPDATE osv_versions SET checked_at=?,malware=?,findings=? WHERE id=?")
        .bind(app.now())
        .bind(report.malware)
        .bind(findings)
        .bind(id)
        .execute(&app.db)
        .await?;
    Ok(())
}

pub(super) async fn scan_targets(app: &App) -> Result<Vec<(i64, String, Identity)>> {
    let rows = sqlx::query_as::<_, (i64, String, String, String, String)>(
        "SELECT v.id,MIN(a.registry),v.ecosystem,v.name,v.version FROM osv_versions v
         JOIN osv_artifacts l ON l.version_id=v.id JOIN artifacts a ON a.id=l.artifact_id
         WHERE a.downloaded_at IS NOT NULL OR v.malware IS NOT NULL GROUP BY v.id ORDER BY v.id",
    )
    .fetch_all(&app.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, registry, ecosystem, name, version)| {
            (
                id,
                registry,
                Identity {
                    ecosystem,
                    name,
                    version,
                },
            )
        })
        .collect())
}

pub(super) async fn evict_blocked(app: &App, version: Option<i64>) -> Result<()> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT a.id FROM artifacts a JOIN osv_artifacts l ON l.artifact_id=a.id
         JOIN osv_versions v ON v.id=l.version_id WHERE v.malware IS NOT NULL AND (? IS NULL OR v.id=?)",
    ).bind(version).bind(version).fetch_all(&app.db).await?;
    for id in ids {
        let _maintenance = app.maintenance.read().await;
        if let Err(error) = cache::evict_if_blocked(app, &id).await {
            tracing::warn!(artifact_id=%id, error=%error.1, "Could not evict blocked cached artifact");
        }
    }
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct PackageSecurity {
    counts: [usize; 5],
    checked_at: Option<i64>,
    blocked: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    versions: Vec<VersionSecurity>,
}

#[derive(Serialize)]
struct VersionSecurity {
    ecosystem: String,
    name: String,
    version: String,
    checked_at: Option<i64>,
    malware: Option<String>,
    findings: Vec<Finding>,
}

pub(crate) async fn package_security(
    app: &App,
    package: &str,
    details: bool,
) -> Result<PackageSecurity> {
    let rows = sqlx::query_as::<_, (String, String, String, Option<i64>, Option<String>, String)>(
        "SELECT DISTINCT v.ecosystem,v.name,v.version,v.checked_at,v.malware,v.findings
         FROM artifacts a JOIN osv_artifacts l ON l.artifact_id=a.id JOIN osv_versions v ON v.id=l.version_id
         WHERE a.package_id=? AND (a.downloaded_at IS NOT NULL OR v.malware IS NOT NULL)
         ORDER BY v.ecosystem,v.name,v.version",
    ).bind(package).fetch_all(&app.db).await?;
    let mut security = PackageSecurity {
        counts: [0; 5],
        checked_at: None,
        blocked: false,
        versions: Vec::new(),
    };
    let mut unique = BTreeMap::<String, u8>::new();
    for (ecosystem, name, version, checked_at, malware, findings) in rows {
        let mut findings: Vec<Finding> = serde_json::from_str(&findings)
            .map_err(|error| Error::from(anyhow::Error::from(error)))?;
        security.blocked |= malware.is_some();
        security.checked_at = security.checked_at.max(checked_at);
        for finding in &findings {
            let level = unique.entry(finding.id.clone()).or_default();
            *level = (*level).max(finding.severity);
        }
        if details {
            findings.sort_by_key(|finding| std::cmp::Reverse(finding.severity));
            security.versions.push(VersionSecurity {
                ecosystem,
                name,
                version,
                checked_at,
                malware,
                findings,
            });
        }
    }
    for severity in unique.values() {
        security.counts[usize::from((*severity).min(4))] += 1;
    }
    Ok(security)
}
