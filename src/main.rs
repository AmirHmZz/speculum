use speculum::{App, auth, cache};
use std::{
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::Arc,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "speculum=info,tower_http=info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "healthcheck") {
        let address = healthcheck_address(listen_address()?);
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()?
            .get(format!("http://{address}/healthz"))
            .send()
            .await?
            .error_for_status()?;
        return Ok(());
    }
    if args == ["admin", "reset-password"] {
        if !Path::new("data/speculum.sqlite").exists() {
            anyhow::bail!("No application database exists; start Speculum first");
        }
        let app = App::open(Path::new("data")).await?;
        let mut password = String::new();
        std::io::stdin().take(1026).read_to_string(&mut password)?;
        let password = password.trim_end_matches(['\r', '\n']).to_owned();
        let hash = auth::hash_password(password)
            .await
            .map_err(|e| anyhow::anyhow!(e.1))?;
        let mut tx = app.db.begin().await?;
        sqlx::query("UPDATE admin SET password_hash=?,must_change_password=1 WHERE id=1")
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM sessions")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        println!("Admin password reset. Start Speculum again.");
        return Ok(());
    }
    if !args.is_empty() {
        anyhow::bail!("Usage: speculum [healthcheck | admin reset-password]");
    }
    let app = App::open(Path::new("data")).await?;
    let listener = tokio::net::TcpListener::bind(listen_address()?).await?;
    tracing::info!(address=%listener.local_addr()?,"Speculum listening");
    speculum::admin::warm_summary(&app);
    let cleanup = tokio::spawn(cleanup_loop(app.clone()));
    let osv = tokio::spawn(speculum::osv::run_periodic_scans(app.clone()));
    axum::serve(
        listener,
        speculum::router(app.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await?;
    cleanup.abort();
    osv.abort();
    let _ = cleanup.await;
    app.deliveries.close();
    app.deliveries.wait().await;
    app.db.close().await;
    Ok(())
}

fn listen_address() -> anyhow::Result<SocketAddr> {
    let ip = std::env::var("SPECULUM_LISTEN_IP").unwrap_or_else(|_| "0.0.0.0".into());
    let port = std::env::var("SPECULUM_LISTEN_PORT").unwrap_or_else(|_| "8080".into());
    Ok(SocketAddr::new(ip.parse()?, port.parse()?))
}

fn healthcheck_address(address: SocketAddr) -> SocketAddr {
    let ip = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, address.port())
}

async fn cleanup_loop(app: Arc<App>) {
    loop {
        if let Err(error) = cache::cleanup(&app).await {
            tracing::error!(message=%error.1,"Cache cleanup failed");
        }
        let interval = app.snapshot().await.settings.cleanup_interval_seconds;
        tokio::select! { _ = tokio::time::sleep(std::time::Duration::from_secs(interval)) => {}, _ = app.config_changed.notified() => {} }
    }
}
async fn shutdown() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::healthcheck_address;

    #[test]
    fn healthcheck_uses_configured_address_and_family() {
        for (bind, probe) in [
            ("0.0.0.0:9000", "127.0.0.1:9000"),
            ("192.0.2.12:8080", "192.0.2.12:8080"),
            ("[::]:9001", "[::1]:9001"),
            ("[::1]:8080", "[::1]:8080"),
        ] {
            assert_eq!(
                healthcheck_address(bind.parse().unwrap()).to_string(),
                probe
            );
        }
    }
}
