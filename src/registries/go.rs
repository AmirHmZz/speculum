use crate::{
    App,
    auth::MirrorIdentity,
    cache::{self, ArtifactInput},
    error::{Error, Result},
};
use axum::{
    Extension,
    extract::{Path, State},
    http::{HeaderMap, Method},
    response::{IntoResponse, Response},
};
use std::sync::Arc;

const REGISTRY: &str = "go";
const TEXT: &str = "text/plain; charset=utf-8";
const JSON: &str = "application/json";
const BINARY: &str = "application/octet-stream";

enum Resource<'a> {
    Metadata {
        package: Option<String>,
        content_type: &'static str,
    },
    Artifact {
        package: String,
        version: String,
        filename: &'a str,
    },
}

// Go encodes uppercase letters as '!' followed by the lowercase form.
fn unescape_case(value: &str) -> Option<String> {
    let mut chars = value.chars();
    let mut decoded = String::with_capacity(value.len());
    while let Some(ch) = chars.next() {
        if ch == '!' {
            decoded.push(
                chars
                    .next()
                    .filter(char::is_ascii_lowercase)?
                    .to_ascii_uppercase(),
            );
        } else if ch.is_ascii_uppercase() {
            return None;
        } else {
            decoded.push(ch);
        }
    }
    Some(decoded)
}

fn module_path(path: &str) -> Option<String> {
    if path.split('/').any(|part| {
        part.is_empty()
            || part.starts_with('.')
            || part.ends_with('.')
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~!".contains(&b))
    }) {
        return None;
    }
    unescape_case(path)
}

fn version(value: &str) -> Option<String> {
    if value.is_empty()
        || value.starts_with('.')
        || value.ends_with('.')
        || !value.chars().all(|ch| {
            ch.is_alphabetic() || ch.is_ascii_digit() || "!#$%&()+,-.=@[]^_{}~ ".contains(ch)
        })
    {
        return None;
    }
    unescape_case(value)
}

fn checksum_content_type(path: &str) -> Option<&'static str> {
    if matches!(path, "supported" | "latest") {
        return Some(TEXT);
    }
    if let Some((module, revision)) = path
        .strip_prefix("lookup/")
        .and_then(|v| v.rsplit_once('@'))
    {
        module_path(module)?;
        version(revision)?;
        return Some(TEXT);
    }
    if let Some(tile) = path.strip_prefix("tile/")
        && tile.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b"datxp.".contains(&b))
        })
    {
        return Some(BINARY);
    }
    None
}

fn parse(path: &str) -> Option<Resource<'_>> {
    if let Some(path) = path.strip_prefix("sumdb/sum.golang.org/") {
        return Some(Resource::Metadata {
            package: None,
            content_type: checksum_content_type(path)?,
        });
    }
    if let Some(path) = path.strip_suffix("/@latest") {
        return Some(Resource::Metadata {
            package: Some(module_path(path)?),
            content_type: JSON,
        });
    }
    let (module, filename) = path.split_once("/@v/")?;
    let package = module_path(module)?;
    if filename == "list" {
        return Some(Resource::Metadata {
            package: Some(package),
            content_type: TEXT,
        });
    }
    let (requested, extension) = filename.rsplit_once('.')?;
    let version = version(requested)?;
    match extension {
        "info" => Some(Resource::Metadata {
            package: Some(package),
            content_type: JSON,
        }),
        "mod" | "zip" => Some(Resource::Artifact {
            package,
            version,
            filename,
        }),
        _ => None,
    }
}

pub async fn resource(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    headers: HeaderMap,
    method: Method,
    identity: Option<Extension<MirrorIdentity>>,
) -> Response {
    match serve(app, &path, headers, method, identity.map(|user| user.0.0)).await {
        Ok(response) => response,
        Err(Error(status, message)) => (status, message).into_response(),
    }
}

async fn serve(
    app: Arc<App>,
    path: &str,
    headers: HeaderMap,
    method: Method,
    user_id: Option<String>,
) -> Result<Response> {
    let resource = parse(path).ok_or_else(Error::not_found)?;
    let maintenance = app.maintenance.read().await;
    let runtime = app.snapshot().await;
    let mut url = reqwest::Url::parse(&runtime.settings.registries[REGISTRY].upstream_url)
        .map_err(|_| Error::upstream("Invalid Go upstream URL"))?;
    url.path_segments_mut()
        .map_err(|_| Error::upstream("Invalid Go upstream path"))?
        .pop_if_empty()
        .extend(path.split('/'));

    match resource {
        Resource::Metadata {
            package,
            content_type,
        } => {
            let bytes = cache::metadata_with(
                &app,
                &runtime,
                REGISTRY,
                url.as_str(),
                "*/*",
                false,
                |bytes, _, _| {
                    if content_type == JSON
                        && !serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|info| {
                            info["Version"]
                                .as_str()
                                .is_some_and(|version| !version.is_empty())
                        })
                    {
                        return Err(Error::upstream("Invalid upstream Go version metadata"));
                    }
                    Ok(bytes.to_vec())
                },
            )
            .await?;
            if let Some(package) = package {
                app.package(REGISTRY, &package).await?;
            }
            Ok(cache::metadata_response(
                bytes,
                content_type,
                &headers,
                &method,
            ))
        }
        Resource::Artifact {
            package,
            version,
            filename,
        } => {
            let item = cache::register(
                &app,
                &runtime,
                ArtifactInput {
                    registry: REGISTRY,
                    package: &package,
                    version: &version,
                    filename,
                    url: url.as_str(),
                    checksums: Default::default(),
                    sidecar: false,
                },
            )
            .await?;
            drop(maintenance);
            cache::serve(app, REGISTRY, &item.id, None, headers, method, user_id).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[test]
    fn accepts_escaped_paths_and_legacy_versions_within_the_go_proxy_namespace() {
        let Some(Resource::Artifact {
            package,
            version,
            filename,
        }) = parse("example.org/!module/@v/v2.1.0+incompatible.zip")
        else {
            panic!("expected a module archive");
        };
        assert_eq!(package, "example.org/Module");
        assert_eq!(version, "v2.1.0+incompatible");
        assert_eq!(filename, "v2.1.0+incompatible.zip");

        for path in [
            "example.org/../mod/@v/list",
            "example.org/Module/@v/list",
            "example.org/!/@v/list",
            "example.org/mod/@v/../bad.zip",
            "sumdb/other.example/lookup/example.org/mod@v1.0.0",
            "sumdb/sum.golang.org/tile/8/0/../latest",
        ] {
            assert!(parse(path).is_none(), "{path}");
        }
    }

    #[tokio::test]
    async fn serves_cached_go_files_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::open(dir.path()).await.unwrap();
        let path = "example.org/!module/@v/v1.0.0.mod";
        let contents = b"module example.org/Module\n";
        let item = cache::register(
            &app,
            &app.snapshot().await,
            ArtifactInput {
                registry: REGISTRY,
                package: "example.org/Module",
                version: "v1.0.0",
                filename: "v1.0.0.mod",
                url: &format!("https://proxy.golang.org/{path}"),
                checksums: Default::default(),
                sidecar: false,
            },
        )
        .await
        .unwrap();
        tokio::fs::write(item.path(&app), contents).await.unwrap();
        sqlx::query("UPDATE artifacts SET downloaded_at=?,size=?,content_type=? WHERE id=?")
            .bind(app.now() - 7 * 86_400)
            .bind(contents.len() as i64)
            .bind(TEXT)
            .bind(item.id)
            .execute(&app.db)
            .await
            .unwrap();
        drop(app);

        let app = App::open(dir.path()).await.unwrap();
        let request = || {
            Request::get("/go/example.org/%21module/@v/v1.0.0.mod")
                .body(Body::empty())
                .unwrap()
        };
        let router = crate::router(app.clone());
        let response = router.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let mut settings = app.snapshot().await.settings;
        settings.registries.get_mut(REGISTRY).unwrap().auth_required = false;
        app.save_settings(settings).await.unwrap();

        let response = router.oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), contents.len())
            .await
            .unwrap();
        assert_eq!(&body[..], contents);
    }
}
