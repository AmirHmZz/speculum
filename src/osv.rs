use crate::{
    App,
    app::Runtime,
    cache::Artifact,
    error::{Error, Result},
    registries::pypi,
};
use axum::http::StatusCode;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, time::Duration};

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
    ecosystem: &'static str,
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
}

pub(crate) async fn check(app: &App, runtime: &Runtime, artifact: &Artifact) -> Result<()> {
    let ecosystem = match artifact.registry.as_str() {
        "npm" => "npm",
        "pypi" => "PyPI",
        "cargo" => "crates.io",
        "go" => "Go",
        _ => return Ok(()),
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
    let query = Query {
        package: Package {
            ecosystem,
            name: &name,
        },
        version,
        page_token: None,
    };
    let result = tokio::time::timeout(
        QUERY_TIMEOUT,
        check_pages(
            &runtime.clients[&artifact.registry],
            &runtime.osv_query_url,
            query,
        ),
    )
    .await
    .unwrap_or(Err("request timed out"));
    match result {
        Ok(Some(id)) => Err(Error(
            StatusCode::FORBIDDEN,
            format!("Package blocked by OSV malware advisory {id}"),
        )),
        Ok(None) => Ok(()),
        Err(reason) => {
            tracing::warn!(ecosystem, package=%name, version, reason, "OSV check failed");
            Err(Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Package security check unavailable".into(),
            ))
        }
    }
}

async fn check_pages(
    client: &Client,
    url: &Url,
    mut query: Query<'_>,
) -> std::result::Result<Option<String>, &'static str> {
    let mut tokens = HashSet::new();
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
        let mut malware = None;
        for advisory in page.vulns {
            if advisory.withdrawn.is_some() {
                continue;
            }
            let id = advisory.id;
            if id.starts_with("MAL-") {
                tracing::warn!(ecosystem=query.package.ecosystem, package=query.package.name, version=query.version, advisory=%id, "OSV malware advisory blocked download");
                malware.get_or_insert(id);
            } else {
                tracing::warn!(ecosystem=query.package.ecosystem, package=query.package.name, version=query.version, advisory=%id, "OSV vulnerability advisory matched");
            }
        }
        if malware.is_some() {
            return Ok(malware);
        }
        let Some(token) = page.next_page_token.filter(|token| !token.is_empty()) else {
            return Ok(None);
        };
        if !tokens.insert(token.clone()) {
            return Err("repeated page token");
        }
        query.page_token = Some(token);
    }
}
