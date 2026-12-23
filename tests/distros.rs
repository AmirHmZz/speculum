use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use reqwest::{Client, Method};
use serde_json::{Value, json};
use sha2::{Digest, Sha256, Sha512};
use speculum::{App, app::Clock, config::DISTROS};
use sqlx::Row;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicUsize, Ordering},
    },
};
use tempfile::TempDir;
use tokio::task::JoinHandle;

struct TestClock(AtomicI64);
impl Clock for TestClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}
#[derive(Default)]
struct Upstream {
    bodies: Mutex<HashMap<String, Bytes>>,
    calls: AtomicUsize,
    package_gets: AtomicUsize,
    heads: AtomicUsize,
    conditional: AtomicUsize,
    status: AtomicU16,
    interrupted: AtomicBool,
    seen_auth: AtomicBool,
    osv_queries: Mutex<Vec<Value>>,
    osv_unavailable: AtomicBool,
    osv_malware: AtomicBool,
    refresh_gate: Mutex<Option<Arc<RefreshGate>>>,
}

#[derive(Default)]
struct RefreshGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

async fn upstream(State(state): State<Arc<Upstream>>, request: Request) -> Response {
    if request.headers().contains_key("authorization") {
        state.seen_auth.store(true, Ordering::SeqCst);
    }
    if request.uri().path() == "/osv" && request.method() == Method::POST {
        let body = axum::body::to_bytes(request.into_body(), 4096)
            .await
            .unwrap();
        state
            .osv_queries
            .lock()
            .unwrap()
            .push(serde_json::from_slice(&body).unwrap());
        return if state.osv_unavailable.load(Ordering::SeqCst) {
            axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
        } else if state.osv_malware.load(Ordering::SeqCst) {
            axum::Json(json!({"vulns":[{"id":"MAL-test"},{"id":"CVE-test"}]})).into_response()
        } else {
            axum::Json(json!({"vulns":[{"id":"CVE-test"},{
                "id":"MAL-withdrawn","withdrawn":"2026-01-01T00:00:00Z"
            }]}))
            .into_response()
        };
    }
    if request.method() == Method::HEAD {
        state.heads.fetch_add(1, Ordering::SeqCst);
    } else {
        state.calls.fetch_add(1, Ordering::SeqCst);
        if [".apk", ".deb", ".udeb"]
            .iter()
            .any(|suffix| request.uri().path().ends_with(suffix))
        {
            state.package_gets.fetch_add(1, Ordering::SeqCst);
        }
    }
    let status = state.status.load(Ordering::SeqCst);
    if status != 0 {
        return Response::builder()
            .status(status)
            .body(Body::empty())
            .unwrap();
    }
    if request.uri().path().ends_with("redirect") {
        return Response::builder()
            .status(302)
            .header("location", "http://localhost:9/outside")
            .body(Body::empty())
            .unwrap();
    }
    let body = state
        .bodies
        .lock()
        .unwrap()
        .get(request.uri().path())
        .cloned()
        .unwrap_or_else(|| Bytes::from_static(b"signed\0repository\n"));
    let etag = format!("\"{:x}\"", Sha256::digest(&body));
    if request
        .headers()
        .get("if-none-match")
        .is_some_and(|value| value == etag.as_str())
    {
        state.conditional.fetch_add(1, Ordering::SeqCst);
        return Response::builder().status(304).body(Body::empty()).unwrap();
    }
    if state.interrupted.load(Ordering::SeqCst) {
        let stream = futures_util::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"partial")),
            Err(std::io::Error::other("fixture interrupted")),
        ]);
        return Response::builder()
            .header("content-length", "1000")
            .body(Body::from_stream(stream))
            .unwrap();
    }
    let gate = state.refresh_gate.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    Response::builder()
        .header("content-type", "application/octet-stream")
        .header("etag", etag)
        .header("last-modified", "Tue, 14 Nov 2023 22:13:20 GMT")
        .header("content-length", body.len())
        .body(if request.method() == Method::HEAD {
            Body::empty()
        } else {
            Body::from(body)
        })
        .unwrap()
}
struct Harness {
    app: Arc<App>,
    clock: Arc<TestClock>,
    upstream: Arc<Upstream>,
    base: String,
    client: Client,
    _dir: TempDir,
    tasks: Vec<JoinHandle<()>>,
}
impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
impl Harness {
    async fn new(auth: bool) -> Self {
        let fixture = Arc::new(Upstream::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new().fallback(upstream).with_state(fixture.clone());
        let origin_task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(TestClock(AtomicI64::new(1700000000)));
        let app = App::open_with_clock(dir.path(), clock.clone())
            .await
            .unwrap();
        app.runtime.write().await.osv_query_url = format!("{origin}/osv").parse().unwrap();
        let mut settings = app.snapshot().await.settings;
        for kind in DISTROS {
            let config = settings.registries.get_mut(kind).unwrap();
            config.upstream_url = format!("{origin}/up/{kind}/");
            config.auth_required = auth;
            config.minimum_release_age_days = 0;
        }
        app.save_settings(settings).await.unwrap();
        sqlx::query("INSERT INTO users(id,username,password_hash,must_change_password,enabled,created_at) VALUES('user','alice','unused',0,1,0)").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO tokens(id,user_id,name,prefix,hash,created_at) VALUES('token','user','fixture','spm_fixture',?,0)")
            .bind(speculum::auth::digest(Self::token())).execute(&app.db).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = speculum::router(app.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            app,
            clock,
            upstream: fixture,
            base,
            client: Client::builder().no_proxy().build().unwrap(),
            _dir: dir,
            tasks: vec![origin_task, task],
        }
    }
    fn token() -> &'static str {
        "spm_fixture_token_that_is_long_enough_for_tests"
    }
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base))
            .basic_auth("alice", Some(Self::token()))
    }
    async fn get(&self, path: &str) -> reqwest::Response {
        self.request(Method::GET, path).send().await.unwrap()
    }
    fn body(&self, path: &str, bytes: impl Into<Bytes>) {
        self.upstream
            .bodies
            .lock()
            .unwrap()
            .insert(format!("/up{path}"), bytes.into());
    }
    fn advance(&self) {
        self.clock.0.fetch_add(301, Ordering::SeqCst);
    }
}

fn apk_v2_index(records: &[u8]) -> Vec<u8> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_size(records.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "APKINDEX", records).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

fn apk_v3_index(name: &str, version: &str, origin: &str) -> Vec<u8> {
    fn value(data: &mut Vec<u8>, tag: u32, values: &[u32]) -> u32 {
        let offset = data.len() as u32;
        data.extend_from_slice(&((values.len() + 1) as u32).to_le_bytes());
        for value in values {
            data.extend_from_slice(&value.to_le_bytes());
        }
        tag | offset
    }
    let mut data = vec![0; 8];
    let mut strings = [0; 4];
    for (field, text) in strings.iter_mut().zip([name, version, origin, "noarch"]) {
        *field = 0x8000_0000 | data.len() as u32;
        data.push(text.len() as u8);
        data.extend_from_slice(text.as_bytes());
    }
    data.resize(data.len().next_multiple_of(4), 0);
    let record = value(
        &mut data,
        0xe000_0000,
        &[strings[0], strings[1], 0, 0, strings[3], 0, strings[2]],
    );
    // apk-tools 3.0 writes package arrays with the object tag.
    let array = value(&mut data, 0xe000_0000, &[record]);
    let root = value(&mut data, 0xe000_0000, &[0, array]);
    data[4..8].copy_from_slice(&root.to_le_bytes());
    let mut adb = b"ADB.indx".to_vec();
    adb.extend_from_slice(&((data.len() + 4) as u32).to_le_bytes());
    adb.extend_from_slice(&data);
    adb.resize(adb.len().next_multiple_of(8), 0);
    let mut compressed = b"ADBc\x02\x01".to_vec();
    compressed.extend(zstd::stream::encode_all(adb.as_slice(), 1).unwrap());
    compressed
}

#[tokio::test]
async fn alpine_osv_blocks_malware_before_downloading_with_both_index_formats() {
    let h = Harness::new(false).await;
    let v2 = "/alpine/v3.22/main/x86_64";
    let v3 = "/alpine/v3.23/main/x86_64";
    let v2_index = format!("{v2}/APKINDEX.tar.gz");
    let v3_index = format!("{v3}/Packages.adb");
    let v2_bytes =
        apk_v2_index(b"P:libdemo-2\nV:1.0-r7\no:demo\n\nP:libdemo-2\nV:1.1-r0\no:unrelated\n\n");
    h.body(&v2_index, v2_bytes.clone());
    h.body(&v3_index, apk_v3_index("libsample", "3.2-r1", "sample"));
    assert_eq!(h.get(&v2_index).await.bytes().await.unwrap(), v2_bytes);
    assert!(h.upstream.osv_queries.lock().unwrap().is_empty());

    let packages = [
        (format!("{v2}/libdemo-2-1.0-r7.apk"), "legacy package bytes"),
        (format!("{v3}/libsample-3.2-r1.apk"), "v3 package bytes"),
    ];
    let queries = [
        json!({"package":{"ecosystem":"Alpine:v3.22","name":"demo"},"version":"1.0-r7"}),
        json!({"package":{"ecosystem":"Alpine:v3.23","name":"sample"},"version":"3.2-r1"}),
    ];
    for (path, body) in &packages {
        h.body(path, *body);
    }
    h.upstream.osv_malware.store(true, Ordering::SeqCst);
    assert_eq!(
        h.request(Method::HEAD, &packages[0].0)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert!(h.upstream.osv_queries.lock().unwrap().is_empty());
    // The v3 package request has to fetch its index before it can check OSV.
    for (path, _) in &packages {
        let response = h.get(path).await;
        assert_eq!(response.status(), 403, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "Package blocked by OSV malware advisory MAL-test"
        );
    }
    assert_eq!(*h.upstream.osv_queries.lock().unwrap(), queries);
    assert_eq!(h.upstream.package_gets.load(Ordering::SeqCst), 0);
    let published: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM artifacts a JOIN distro_resources r ON r.artifact_id=a.id
         WHERE a.registry='alpine' AND a.is_sidecar=0 AND
               (a.downloaded_at IS NOT NULL OR r.generation IS NOT NULL)",
    )
    .fetch_one(&h.app.db)
    .await
    .unwrap();
    assert_eq!(published, 0);

    // Ordinary CVEs and withdrawn malware advisories let both artifacts through.
    h.upstream.osv_malware.store(false, Ordering::SeqCst);
    for (path, body) in &packages {
        for _ in 0..2 {
            let response = h.get(path).await;
            assert_eq!(response.status(), 200, "{path}");
            assert_eq!(response.text().await.unwrap(), *body);
        }
    }
    assert_eq!(
        *h.upstream.osv_queries.lock().unwrap(),
        [queries.as_slice(), queries.as_slice()].concat()
    );
    assert_eq!(h.upstream.package_gets.load(Ordering::SeqCst), 2);

    // Keep serving newly requested packages when OSV is unavailable.
    h.upstream.osv_unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        h.get("/alpine/v3.23/main/noarch/libsample-3.2-r1.apk")
            .await
            .status(),
        200
    );
    assert_eq!(h.upstream.osv_queries.lock().unwrap()[4], queries[1]);
    assert!(!h.upstream.seen_auth.load(Ordering::SeqCst));
}

#[tokio::test]
async fn distro_release_age_keeps_signed_indexes_and_holds_package_downloads() {
    let h = Harness::new(false).await;
    let mut settings = h.app.snapshot().await.settings;
    for kind in ["alpine", "debian"] {
        settings
            .registries
            .get_mut(kind)
            .unwrap()
            .minimum_release_age_days = 7;
    }
    h.app.save_settings(settings).await.unwrap();

    let v2 = "/alpine/v3.22/main/x86_64";
    let v3 = "/alpine/v3.23/main/x86_64";
    let index_contents = [
        (
            format!("{v2}/APKINDEX.tar.gz"),
            apk_v2_index(b"P:demo\nV:1.0-r0\n"),
        ),
        (
            format!("{v3}/Packages.adb"),
            apk_v3_index("demo", "1.0-r0", "demo"),
        ),
        (
            "/debian/dists/stable/InRelease".to_string(),
            b"signed release".to_vec(),
        ),
    ];
    for (path, bytes) in index_contents {
        h.body(&path, bytes.clone());
        assert_eq!(h.get(&path).await.bytes().await.unwrap(), bytes);
    }
    let packages = [
        format!("{v2}/demo-1.0-r0.apk"),
        format!("{v3}/demo-1.0-r0.apk"),
        "/debian/pool/main/d/demo/demo_1.0_amd64.deb".to_string(),
        "/debian/pool/main/d/demo/demo_1.0.dsc".to_string(),
    ];
    for path in &packages {
        h.body(path, "package bytes");
        let response = h.get(path).await;
        assert_eq!(response.status(), 403, "{path}");
        assert!(response.text().await.unwrap().contains("release age hold"));
    }
    assert_eq!(h.upstream.package_gets.load(Ordering::SeqCst), 0);

    let mut settings = h.app.snapshot().await.settings;
    settings
        .registries
        .get_mut("alpine")
        .unwrap()
        .release_age_exceptions = vec![packages[0].strip_prefix("/alpine/").unwrap().into()];
    h.app.save_settings(settings).await.unwrap();
    assert_eq!(h.get(&packages[0]).await.status(), 200);
    assert_eq!(h.get(&packages[1]).await.status(), 403);
    h.clock.0.fetch_add(7 * 86_400, Ordering::SeqCst);
    for path in packages {
        assert_eq!(h.get(&path).await.text().await.unwrap(), "package bytes");
    }
}

#[tokio::test]
async fn apt_osv_checks_exact_source_versions_for_all_mirrors() {
    use std::io::Write;
    let h = Harness::new(false).await;
    let cases = [
        ("debian", "bookworm", "Debian:12", "main", "amd64"),
        (
            "debian-security",
            "bookworm-security",
            "Debian:12",
            "updates/main",
            "amd64",
        ),
        ("ubuntu", "noble", "Ubuntu:24.04:LTS", "main", "amd64"),
        (
            "ubuntu-security",
            "noble-security",
            "Ubuntu:24.04:LTS",
            "main",
            "amd64",
        ),
        (
            "ubuntu-ports",
            "noble-updates",
            "Ubuntu:24.04:LTS",
            "main",
            "arm64",
        ),
    ];
    let mut paths = Vec::new();
    let mut queries = Vec::new();
    for (registry, suite, ecosystem, component, arch) in cases {
        let pool = format!("pool/{component}/d/demo/libdemo_2.0+b1_{arch}.deb");
        let path = format!("/{registry}/{pool}");
        let record = format!(
            "Package: libdemo\nSource: demo (1:2.0-1)\nVersion: 1:2.0-1+b1\nFilename: {pool}\n\n"
        );
        let index_root = format!("/{registry}/dists/{suite}/main/binary-{arch}");
        let (index, bytes) = match registry {
            "debian" => (format!("{index_root}/Packages"), record.into_bytes()),
            "ubuntu-security" => {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(record.as_bytes()).unwrap();
                (
                    format!("{index_root}/Packages.gz"),
                    encoder.finish().unwrap(),
                )
            }
            "ubuntu-ports" => (
                format!("{index_root}/Packages.zst"),
                zstd::stream::encode_all(record.as_bytes(), 1).unwrap(),
            ),
            _ => {
                let mut encoder = xz2::write::XzEncoder::new(Vec::new(), 1);
                encoder.write_all(record.as_bytes()).unwrap();
                let bytes = encoder.finish().unwrap();
                let digest = format!("{:x}", Sha256::digest(&bytes));
                (format!("{index_root}/by-hash/SHA256/{digest}"), bytes)
            }
        };
        h.body(&index, bytes.clone());
        assert_eq!(h.get(&index).await.bytes().await.unwrap(), bytes);
        if registry == "debian" {
            // The same pool file appears in two suites. Bind the stable alias by hash.
            let alias = "/debian/dists/stable/main/binary-amd64/Packages";
            let release = format!(
                "Codename: trixie\nVersion: 13.0\nSHA256:\n {:x} {} main/binary-amd64/Packages\n",
                Sha256::digest(&bytes),
                bytes.len()
            );
            h.body(alias, bytes);
            h.body("/debian/dists/stable/InRelease", release);
            assert_eq!(h.get("/debian/dists/stable/InRelease").await.status(), 200);
            assert_eq!(h.get(alias).await.status(), 200);
        }
        h.body(&path, "fixture deb");
        paths.push(path);
        queries.push(json!({"package":{"ecosystem":ecosystem,"name":"demo"},"version":"1:2.0-1"}));
        if registry == "debian" {
            queries.push(
                json!({"package":{"ecosystem":"Debian:13","name":"demo"},"version":"1:2.0-1"}),
            );
        }
    }
    assert!(h.upstream.osv_queries.lock().unwrap().is_empty());
    h.upstream.osv_malware.store(true, Ordering::SeqCst);
    for path in &paths {
        let response = h.get(path).await;
        assert_eq!(response.status(), 403, "{path}");
        assert!(response.text().await.unwrap().contains("MAL-test"));
    }
    assert_eq!(h.upstream.package_gets.load(Ordering::SeqCst), 0);
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM artifacts WHERE is_sidecar=0 AND downloaded_at IS NOT NULL",
    )
    .fetch_one(&h.app.db)
    .await
    .unwrap();
    assert_eq!(stored, 0);
    h.upstream.osv_queries.lock().unwrap().clear();
    h.upstream.osv_malware.store(false, Ordering::SeqCst);
    for path in &paths {
        assert_eq!(h.get(path).await.text().await.unwrap(), "fixture deb");
        assert_eq!(h.get(path).await.status(), 200);
    }
    let mut seen: Vec<_> = h
        .upstream
        .osv_queries
        .lock()
        .unwrap()
        .iter()
        .map(Value::to_string)
        .collect();
    let mut expected: Vec<_> = queries.iter().map(Value::to_string).collect();
    seen.sort();
    expected.sort();
    assert_eq!(seen, expected);
    assert_eq!(h.upstream.package_gets.load(Ordering::SeqCst), paths.len());

    h.upstream.osv_malware.store(true, Ordering::SeqCst);
    speculum::osv::scan_cached(&h.app).await.unwrap();
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM artifacts WHERE is_sidecar=0 AND downloaded_at IS NOT NULL",
    )
    .fetch_one(&h.app.db)
    .await
    .unwrap();
    assert_eq!(stored, 0);
    h.upstream.osv_unavailable.store(true, Ordering::SeqCst);
    for path in &paths {
        assert_eq!(h.get(path).await.status(), 403, "{path}");
    }
    assert_eq!(h.upstream.package_gets.load(Ordering::SeqCst), paths.len());
}

#[tokio::test]
async fn distro_authentication_covers_indexes_packages_and_cache_hits() {
    let h = Harness::new(true).await;
    for kind in DISTROS {
        let path = if kind == "alpine" {
            format!("/{kind}/v3.23/main/x86_64/APKINDEX.tar.gz")
        } else {
            format!("/{kind}/dists/stable/InRelease")
        };
        let response = h
            .client
            .get(format!("{}{path}", h.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        assert!(
            response.headers()["www-authenticate"]
                .to_str()
                .unwrap()
                .starts_with("Basic ")
        );
        assert_eq!(
            h.get(&path).await.bytes().await.unwrap(),
            "signed\0repository\n"
        );
        assert_eq!(h.get(&path).await.status(), 200);
        assert_eq!(
            h.client
                .get(format!("{}{path}", h.base))
                .basic_auth("bob", Some(Harness::token()))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            h.client
                .get(format!("{}{path}", h.base))
                .bearer_auth(Harness::token())
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
    assert!(!h.upstream.seen_auth.load(Ordering::SeqCst));
    let used: i64 =
        sqlx::query_scalar("SELECT last_used_at FROM token_usage WHERE token_id='token'")
            .fetch_one(&h.app.db)
            .await
            .unwrap();
    assert_eq!(used, 1700000000);
    sqlx::query("UPDATE users SET enabled=0 WHERE id='user'")
        .execute(&h.app.db)
        .await
        .unwrap();
    assert_eq!(h.get("/debian/dists/stable/InRelease").await.status(), 401);
    sqlx::query("UPDATE users SET enabled=1 WHERE id='user'")
        .execute(&h.app.db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tokens")
        .execute(&h.app.db)
        .await
        .unwrap();
    assert_eq!(h.get("/debian/dists/stable/InRelease").await.status(), 401);
    let mut settings = h.app.snapshot().await.settings;
    settings.registries.get_mut("debian").unwrap().auth_required = false;
    settings.registries.get_mut("alpine").unwrap().enabled = false;
    h.app.save_settings(settings).await.unwrap();
    assert_eq!(h.get("/debian/dists/stable/InRelease").await.status(), 200);
    assert_eq!(h.get("/alpine/v3.23/main/x86_64/a.apk").await.status(), 404);
}

#[tokio::test]
async fn indexes_revalidate_and_preserve_signed_bytes_and_client_validators() {
    let h = Harness::new(false).await;
    let path = "/debian/dists/stable/InRelease";
    h.body(path, Bytes::from_static(b"first\0signed\r\n"));
    let first = h.get(path).await;
    let etag = first.headers()["etag"].clone();
    assert_eq!(first.bytes().await.unwrap(), b"first\0signed\r\n"[..]);
    assert_eq!(
        h.request(Method::GET, path)
            .header("if-none-match", &etag)
            .send()
            .await
            .unwrap()
            .status(),
        304
    );
    h.advance();
    assert_eq!(h.get(path).await.status(), 200);
    assert_eq!(h.upstream.conditional.load(Ordering::SeqCst), 1);
    h.body(path, "second signed content");
    let response = h
        .request(Method::GET, path)
        .header("cache-control", "no-cache")
        .send()
        .await
        .unwrap();
    assert_ne!(response.headers()["etag"], etag);
    assert_eq!(response.text().await.unwrap(), "second signed content");
    let response = h
        .request(Method::GET, path)
        .header("range", "bytes=0-5")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(response.text().await.unwrap(), "second");
    assert_eq!(
        h.request(Method::GET, path)
            .header("range", "bytes=0-5")
            .header("if-range", &etag)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        h.request(Method::GET, path)
            .header("range", "bytes=500-")
            .send()
            .await
            .unwrap()
            .status(),
        416
    );
}

#[tokio::test]
async fn immutable_files_are_isolated_and_by_hash_is_verified() {
    let h = Harness::new(false).await;
    for path in [
        "/debian/pool/main/f/foo/foo_1_amd64.deb",
        "/alpine/v3.23/main/x86_64/foo-1-r0.apk",
        "/alpine/v3.23/main/aarch64/foo-1-r0.apk",
    ] {
        h.body(path, path.to_owned());
        assert_eq!(h.get(path).await.text().await.unwrap(), path);
    }
    h.advance();
    h.upstream.status.store(503, Ordering::SeqCst);
    assert_eq!(
        h.get("/alpine/v3.23/main/x86_64/foo-1-r0.apk")
            .await
            .status(),
        200
    );
    h.upstream.status.store(0, Ordering::SeqCst);
    for (algorithm, digest) in [
        ("SHA256", format!("{:x}", Sha256::digest(b"index"))),
        ("SHA512", format!("{:x}", Sha512::digest(b"index"))),
    ] {
        let path = format!("/debian/dists/stable/main/binary-amd64/by-hash/{algorithm}/{digest}");
        h.body(&path, "index");
        assert_eq!(h.get(&path).await.text().await.unwrap(), "index");
    }
    h.upstream.status.store(503, Ordering::SeqCst);
    for path in [
        "/debian/pool/main/f/foo/foo_1_amd64.deb".to_owned(),
        "/alpine/v3.23/main/x86_64/foo-1-r0.apk".to_owned(),
        format!(
            "/debian/dists/stable/main/binary-amd64/by-hash/SHA512/{:x}",
            Sha512::digest(b"index")
        ),
    ] {
        for method in [Method::GET, Method::HEAD] {
            assert_eq!(
                h.request(method, &path)
                    .header("cache-control", "no-cache")
                    .send()
                    .await
                    .unwrap()
                    .status(),
                200
            );
        }
    }
    let mut settings = h.app.snapshot().await.settings;
    settings
        .registries
        .get_mut("alpine")
        .unwrap()
        .cache_lifetime_seconds = Some(1);
    h.app.save_settings(settings).await.unwrap();
    assert_eq!(
        h.get("/alpine/v3.23/main/x86_64/foo-1-r0.apk")
            .await
            .status(),
        502
    );
    h.upstream.status.store(0, Ordering::SeqCst);
    let bad = format!(
        "/debian/dists/stable/main/binary-amd64/by-hash/SHA256/{}",
        "0".repeat(64)
    );
    assert_eq!(h.get(&bad).await.status(), 502);
    assert_eq!(
        std::fs::read_dir(h._dir.path().join("tmp"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn stale_fallback_is_limited_to_network_and_server_errors() {
    let h = Harness::new(false).await;
    let path = "/alpine/v3.23/main/x86_64/APKINDEX.tar.gz";
    assert_eq!(h.get(path).await.status(), 200);
    h.advance();
    h.upstream.status.store(503, Ordering::SeqCst);
    assert_eq!(
        h.get(path).await.text().await.unwrap(),
        "signed\0repository\n"
    );
    assert_eq!(h.get("/debian/dists/new/InRelease").await.status(), 502);
    h.upstream.status.store(404, Ordering::SeqCst);
    assert_eq!(h.get(path).await.status(), 404);
    h.upstream.status.store(304, Ordering::SeqCst);
    assert_eq!(h.get("/debian/dists/new/InRelease").await.status(), 502);
    h.upstream.status.store(0, Ordering::SeqCst);
    h.body(path, "new body");
    h.upstream.interrupted.store(true, Ordering::SeqCst);
    assert_eq!(
        h.get(path).await.text().await.unwrap(),
        "signed\0repository\n"
    );
    h.upstream.interrupted.store(false, Ordering::SeqCst);
    h.tasks[0].abort();
    tokio::task::yield_now().await;
    assert_eq!(
        h.get(path).await.text().await.unwrap(),
        "signed\0repository\n"
    );
}

#[tokio::test]
async fn cold_head_does_not_download_and_concurrent_gets_share_a_body() {
    let h = Harness::new(false).await;
    let path = "/debian/pool/main/f/foo/foo_1_amd64.deb";
    assert_eq!(
        h.request(Method::HEAD, path).send().await.unwrap().status(),
        200
    );
    assert_eq!(h.upstream.heads.load(Ordering::SeqCst), 1);
    assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);
    let responses = futures_util::future::join_all((0..12).map(|_| h.get(path))).await;
    for response in responses {
        assert_eq!(response.bytes().await.unwrap(), "signed\0repository\n");
    }
    assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.request(Method::HEAD, path).send().await.unwrap().status(),
        200
    );
    assert_eq!(h.upstream.heads.load(Ordering::SeqCst), 1);
    let row = sqlx::query("SELECT requests,upstream_downloads FROM packages WHERE name=?")
        .bind(path.trim_start_matches("/debian/"))
        .fetch_one(&h.app.db)
        .await
        .unwrap();
    assert_eq!(row.get::<i64, _>("requests"), 12);
    assert_eq!(row.get::<i64, _>("upstream_downloads"), 1);
}

#[tokio::test]
async fn large_indexes_evict_cleanly_and_changed_origins_do_not_reuse_files() {
    let h = Harness::new(false).await;
    let path = "/debian/dists/stable/main/binary-amd64/Packages";
    let bytes = Bytes::from(vec![b'X'; 65 * 1024 * 1024]);
    h.body(path, bytes.clone());
    assert_eq!(h.get(path).await.bytes().await.unwrap(), bytes);
    let id: String = sqlx::query_scalar("SELECT artifact_id FROM distro_resources WHERE relative_path='dists/stable/main/binary-amd64/Packages'").fetch_one(&h.app.db).await.unwrap();
    speculum::cache::evict(&h.app, &id, false).await.unwrap();
    assert_eq!(
        std::fs::read_dir(h._dir.path().join("distro"))
            .unwrap()
            .count(),
        0
    );
    h.body(path, "new index");
    assert_eq!(h.get(path).await.text().await.unwrap(), "new index");
    let mut settings = h.app.snapshot().await.settings;
    settings
        .registries
        .get_mut("debian")
        .unwrap()
        .upstream_url
        .push_str("changed/");
    h.app.save_settings(settings).await.unwrap();
    assert_eq!(
        h.get(path).await.text().await.unwrap(),
        "signed\0repository\n"
    );
    assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn paths_and_redirects_cannot_escape_the_configured_upstream() {
    let h = Harness::new(false).await;
    for path in [
        "/debian/dists/%252e%252e/secret",
        "/debian/dists/a%2fb%2f..%2f..%2fsecret",
        "/debian/dists/%5csecret",
        "/debian/dists/a%00b",
        "/debian/dists/a%3fb",
        "/debian/dists/a%23b",
    ] {
        assert_eq!(h.get(path).await.status(), 400, "{path}");
    }
    assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);
    assert_eq!(h.get("/debian/dists/redirect").await.status(), 502);
    assert_eq!(h.get("/debian/not-a-repository/file").await.status(), 404);
}

#[tokio::test]
async fn index_refresh_waits_for_readers_and_does_not_replace_their_generation() {
    let h = Arc::new(Harness::new(false).await);
    let path = "/debian/dists/stable/main/binary-amd64/Packages";
    let original = Bytes::from(vec![b'A'; 16 * 1024 * 1024]);
    h.body(path, original.clone());
    let reader = h.get(path).await;
    h.body(path, "replacement index");
    let refresh_harness = h.clone();
    let refresh = tokio::spawn(async move {
        refresh_harness
            .request(Method::GET, path)
            .header("cache-control", "no-cache")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !refresh.is_finished(),
        "refresh must wait for the prior generation's reader"
    );
    assert_eq!(reader.bytes().await.unwrap(), original);
    assert_eq!(refresh.await.unwrap(), "replacement index");
    assert_eq!(
        std::fs::read_dir(h._dir.path().join("distro"))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn distro_retention_cleanup_and_registry_clear_preserve_statistics() {
    let h = Harness::new(false).await;
    let path = "/debian/dists/stable/InRelease";
    assert_eq!(h.get(path).await.status(), 200);
    let mut settings = h.app.snapshot().await.settings;
    settings
        .registries
        .get_mut("debian")
        .unwrap()
        .cache_lifetime_seconds = Some(1);
    h.app.save_settings(settings).await.unwrap();
    h.advance();
    speculum::cache::cleanup(&h.app).await.unwrap();
    assert_eq!(
        std::fs::read_dir(h._dir.path().join("distro"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(h.get(path).await.status(), 200);
    sqlx::query("UPDATE admin SET must_change_password=0")
        .execute(&h.app.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions(id,csrf,created_at) VALUES(?,'fixture-csrf',?)")
        .bind(speculum::auth::digest("fixture-session"))
        .bind(h.clock.now())
        .execute(&h.app.db)
        .await
        .unwrap();
    let result = h
        .client
        .delete(format!("{}/api/admin/cache/debian", h.base))
        .header("cookie", "speculum_session=fixture-session")
        .header("x-csrf-token", "fixture-csrf")
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 204);
    assert_eq!(
        std::fs::read_dir(h._dir.path().join("distro"))
            .unwrap()
            .count(),
        0
    );
    let requests: i64 = sqlx::query_scalar("SELECT requests FROM packages WHERE registry='debian'")
        .fetch_one(&h.app.db)
        .await
        .unwrap();
    assert_eq!(requests, 2);
    h.upstream.status.store(503, Ordering::SeqCst);
    assert_eq!(h.get(path).await.status(), 502);
}

#[tokio::test]
async fn reader_queued_during_distro_refresh_uses_new_body_and_size() {
    let h = Harness::new(false).await;
    let path = "/debian/dists/stable/InRelease";
    h.body(path, "old");
    assert_eq!(h.get(path).await.text().await.unwrap(), "old");
    h.advance();
    h.body(path, "replacement with a larger size");
    let gate = Arc::new(RefreshGate::default());
    *h.upstream.refresh_gate.lock().unwrap() = Some(gate.clone());
    let refresh = tokio::spawn(h.request(Method::GET, path).send());
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let mut queued = tokio::spawn(h.request(Method::GET, path).send());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut queued)
            .await
            .is_err()
    );
    *h.upstream.refresh_gate.lock().unwrap() = None;
    gate.release.notify_one();
    for task in [refresh, queued] {
        let response = task.await.unwrap().unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.content_length(), Some(30));
        assert_eq!(
            response.text().await.unwrap(),
            "replacement with a larger size"
        );
    }
}

#[tokio::test]
async fn disk_generations_survive_restart_and_missing_bodies_are_invalidated() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(dir.path()).await.unwrap();
    let runtime = app.snapshot().await;
    let item = speculum::cache::register(
        &app,
        &runtime,
        speculum::cache::ArtifactInput {
            registry: "debian",
            package: "dists/stable/InRelease",
            version: "",
            filename: "InRelease",
            url: "https://deb.debian.org/debian/dists/stable/InRelease",
            checksums: Default::default(),
            sidecar: true,
        },
    )
    .await
    .unwrap();
    let generation = uuid::Uuid::new_v4().to_string();
    let body_path = dir.path().join("distro").join(&generation);
    std::fs::write(&body_path, b"cached signed index").unwrap();
    sqlx::query("UPDATE artifacts SET downloaded_at=1,size=19 WHERE id=?")
        .bind(&item.id)
        .execute(&app.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO distro_resources(artifact_id,relative_path,immutable,generation,validated_at,body_hash) VALUES(?,'dists/stable/InRelease',0,?,1,'hash')")
        .bind(&item.id).bind(&generation).execute(&app.db).await.unwrap();
    drop(runtime);
    drop(app);
    let app = App::open(dir.path()).await.unwrap();
    assert_eq!(std::fs::read(&body_path).unwrap(), b"cached signed index");
    assert!(
        speculum::cache::artifact(&app, &item.id)
            .await
            .unwrap()
            .downloaded_at
            .is_some()
    );
    drop(app);
    std::fs::remove_file(body_path).unwrap();
    let app = App::open(dir.path()).await.unwrap();
    assert!(
        speculum::cache::artifact(&app, &item.id)
            .await
            .unwrap()
            .downloaded_at
            .is_none()
    );
    let generation: Option<String> =
        sqlx::query_scalar("SELECT generation FROM distro_resources WHERE artifact_id=?")
            .bind(&item.id)
            .fetch_one(&app.db)
            .await
            .unwrap();
    assert!(generation.is_none());
    sqlx::query("UPDATE artifacts SET downloaded_at=1,size=19 WHERE id=?")
        .bind(&item.id)
        .execute(&app.db)
        .await
        .unwrap();
    let orphan = dir
        .path()
        .join("distro")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::write(&orphan, b"interrupted eviction").unwrap();
    drop(app);
    let app = App::open(dir.path()).await.unwrap();
    let item = speculum::cache::artifact(&app, &item.id).await.unwrap();
    assert!(item.downloaded_at.is_none());
    assert_eq!(item.size, 0);
    assert!(!orphan.exists());
}

#[tokio::test]
async fn existing_settings_users_tokens_artifacts_and_generations_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(dir.path()).await.unwrap();
    let mut settings = app.snapshot().await.settings;
    for kind in DISTROS {
        settings.registries.remove(kind);
    }
    settings.registries.remove("go");
    settings.registries.get_mut("npm").unwrap().enabled = false;
    let encrypted = app
        .secret
        .encrypt(&serde_json::to_vec(&settings).unwrap())
        .unwrap();
    sqlx::query("UPDATE settings SET value=?")
        .bind(encrypted)
        .execute(&app.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users(id,username,password_hash,enabled,created_at) VALUES('legacy','legacy','hash',1,0)").execute(&app.db).await.unwrap();
    sqlx::query("INSERT INTO tokens(id,user_id,name,prefix,hash,created_at) VALUES('legacy','legacy','name','prefix','hash',0)").execute(&app.db).await.unwrap();
    let runtime = app.snapshot().await;
    let old = speculum::cache::register(
        &app,
        &runtime,
        speculum::cache::ArtifactInput {
            registry: "pypi",
            package: "legacy",
            version: "1",
            filename: "legacy.whl",
            url: "https://files.pythonhosted.org/legacy.whl",
            checksums: Default::default(),
            sidecar: false,
        },
    )
    .await
    .unwrap();
    std::fs::write(old.path(&app), b"legacy cached wheel").unwrap();
    sqlx::query("UPDATE artifacts SET downloaded_at=1,size=19 WHERE id=?")
        .bind(&old.id)
        .execute(&app.db)
        .await
        .unwrap();
    std::fs::write(dir.path().join("distro/orphan"), b"orphan").unwrap();
    drop(runtime);
    drop(app);
    let app = App::open(dir.path()).await.unwrap();
    let settings = app.snapshot().await.settings;
    assert_eq!(
        settings.registries.len(),
        speculum::config::REGISTRIES.len()
    );
    assert_eq!(
        settings.registries["go"].upstream_url,
        "https://proxy.golang.org/"
    );
    assert!(settings.registries["go"].auth_required);
    assert!(!settings.registries["npm"].enabled);
    app.save_settings(settings).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tokens WHERE id='legacy'")
            .fetch_one(&app.db)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        std::fs::read(old.path(&app)).unwrap(),
        b"legacy cached wheel"
    );
    assert!(!dir.path().join("distro/orphan").exists());
}
