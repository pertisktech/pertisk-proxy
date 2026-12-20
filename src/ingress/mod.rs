//! Kubernetes Ingress mode: reconcile Ingress + Gateway API into the Pingora router and admin UI.

#[cfg(feature = "ingress")]
mod controller;
#[cfg(all(feature = "ingress", feature = "h3-quinn"))]
mod kube_h3;
#[cfg(feature = "ingress")]
pub mod gateway_api;
#[cfg(feature = "ingress")]
mod leader_election;
#[cfg(feature = "ingress")]
pub mod pertisk_crd;

#[cfg(feature = "ingress")]
pub use controller::{IngressController, IngressControllerConfig};

#[cfg(feature = "ingress")]
fn load_controller_config() -> IngressControllerConfig {
    let ingress_class = std::env::var("PERTISK_INGRESS_CLASS")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::var("INGRESS_CLASS")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .or_else(|| Some("pertisk".to_string()));

    let gateway_class = std::env::var("PERTISK_GATEWAY_CLASS")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or(ingress_class.clone());

    let namespace = std::env::var("PERTISK_WATCH_NAMESPACE")
        .ok()
        .or_else(|| std::env::var("WATCH_NAMESPACE").ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    let gateway_api_enabled = std::env::var("PERTISK_GATEWAY_API_ENABLED")
        .ok()
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(true);

    let gateway_controller_name = std::env::var("PERTISK_GATEWAY_CONTROLLER_NAME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "pertisk.tech/ingress-controller".to_string());

    IngressControllerConfig {
        namespace,
        ingress_class,
        gateway_class,
        gateway_api_enabled,
        gateway_controller_name,
        default_backend_port: 80,
    }
}

/// Prefer HTTP/3 to the apiserver; `PERTISK_KUBE_HTTP3=false` keeps TCP.
#[cfg(feature = "ingress")]
async fn kube_client(tcp: kube::Client) -> kube::Client {
    #[cfg(feature = "h3-quinn")]
    if leader_election::env_flag("PERTISK_KUBE_HTTP3", true) {
        match kube_h3::connect(tcp.clone()).await {
            Ok(client) => return client,
            Err(err) => tracing::warn!(error = %err, "Kubernetes API over HTTP/3 unavailable; using TCP"),
        }
    }
    tcp
}

#[cfg(feature = "ingress")]
pub fn run() -> anyhow::Result<()> {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::api::{self, LeaderElectionState};
    use crate::config::IngressConfig;
    use crate::h3::{self, H3Config};
    use crate::log::{ProxyLog, ProxyLogEntry};
    use crate::logging;
    use crate::proxy_config::Config;
    use crate::runtime;
    use crate::server;
    use crate::tls::{CertStore, Http01ChallengeStore};
    use crate::Router;
    use kube::Client;
    use tokio::sync::RwLock;
    use tracing::info;

    crate::tls::init_crypto_provider();

    let proxy_log = Arc::new(ProxyLog::new(10_000));
    logging::init(Some(Arc::clone(&proxy_log)));

    let runtime_cfg = runtime::runtime_config_from_env(&runtime::ingress_runtime_env())?;
    let tokio_runtime = runtime::build_runtime(&runtime_cfg, "pertisk-proxy-ingress-worker")?;

    let ingress_env = IngressConfig::from_env()?;
    let controller_config = load_controller_config();

    info!(
        binary = "pertisk-proxy-ingress",
        mode = "ingress",
        ingress_class = ?controller_config.ingress_class,
        gateway_class = ?controller_config.gateway_class,
        gateway_api_enabled = controller_config.gateway_api_enabled,
        "starting pertisk-proxy-ingress"
    );

    let leader_enabled = leader_election::env_flag("PERTISK_LEADER_ELECTION_ENABLED", true);
    let namespace = leader_election::resolve_namespace();
    let lease_name = leader_election::resolve_lease_name("pertisk-ingress-leader");

    let (client, leader_state) = tokio_runtime.block_on(async {
        let client = kube_client(Client::try_default().await?).await;
        let leader_state = if leader_enabled {
            let config = leader_election::LeaderElectionConfig {
                namespace: namespace.clone(),
                lease_name: lease_name.clone(),
                holder_id: leader_election::resolve_holder_id(),
                lease_duration_seconds: leader_election::resolve_lease_duration_seconds(),
                renew_interval_seconds: leader_election::resolve_renew_interval_seconds(),
            };
            Some(leader_election::start_leader_election(client.clone(), config).await)
        } else {
            info!("Leader election disabled (PERTISK_LEADER_ELECTION_ENABLED=false)");
            None
        };
        Ok::<_, anyhow::Error>((client, leader_state))
    })?;

    let router = Router::new();
    let cert_store = Arc::new(CertStore::new());
    let runtime_config = Arc::new(RwLock::new(Config::default()));
    let certs_dir = std::env::var("PERTISK_CERTS_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("pertisk-proxy-certs"));
    std::fs::create_dir_all(&certs_dir).ok();

    // Ingress mode: routes/TLS come from Kubernetes. Admin DB is optional
    // (PERTISK_DB_PATH for SQLite, or PERTISK_DB_BACKEND=scylla) for named policies.
    let want_db = std::env::var_os("PERTISK_DB_PATH").is_some()
        || matches!(
            crate::config::resolve_db_backend(),
            crate::config::DbBackendKind::Scylla
        );
    let db = if !want_db {
        info!(
            "ingress mode: admin DB disabled (set PERTISK_DB_PATH or PERTISK_DB_BACKEND=scylla for named policies)"
        );
        None
    } else {
        match tokio_runtime.block_on(crate::db::Database::open_from_env()) {
            Ok(database) => {
                info!(
                    backend = if database.is_scylla() {
                        "scylla"
                    } else {
                        "sqlite"
                    },
                    path = %database.path().display(),
                    "opened admin DB for Access Control / WAF policies"
                );
                Some(Arc::new(database))
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "admin DB requested but unavailable; named policies disabled"
                );
                None
            }
        }
    };
    if let Some(ref database) = db {
        if let Ok(Some(stored)) = tokio_runtime.block_on(database.get_proxy_config()) {
            let mut cfg = tokio_runtime.block_on(runtime_config.write());
            cfg.access_lists = stored.access_lists;
            cfg.waf_policies = stored.waf_policies;
        }
    }

    let proxy_log_enabled = Arc::new(AtomicBool::new(
        std::env::var("PERTISK_PROXY_LOG")
            .ok()
            .map(|v| {
                !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            })
            .unwrap_or(false),
    ));
    let access_log = crate::access_log::AccessLogSink::new(Arc::clone(&proxy_log));
    access_log.set_enabled(false);
    if let Some(ref database) = db {
        // start_scylla_writer uses tokio::spawn — must run inside the runtime.
        tokio_runtime.block_on(async {
            if let Ok(settings) = database.get_logging_settings().await {
                // H3/warehouse sink follows logging_settings only; legacy proxy_log stays Pingora UI.
                access_log.set_enabled(settings.enabled);
                proxy_log_enabled.store(
                    settings.enabled
                        || proxy_log_enabled.load(std::sync::atomic::Ordering::Relaxed),
                    std::sync::atomic::Ordering::Relaxed,
                );
                access_log.set_storage(settings.storage);
                #[cfg(feature = "scylla-db")]
                if settings.storage == crate::db::LogStorageBackend::Scylla {
                    if let Some(session) = database.scylla_session_arc() {
                        access_log.start_scylla_writer(session);
                    }
                }
            }
        });
    }
    let metrics = crate::metrics::ProxyMetrics::new();

    let controller = Arc::new(IngressController::new(
        client.clone(),
        controller_config.clone(),
        Arc::clone(&router),
        Arc::clone(&runtime_config),
        Arc::clone(&cert_store),
        Arc::clone(&proxy_log),
    ));

    let leader_election_state = Some(LeaderElectionState {
        enabled: leader_enabled,
        is_leader: leader_state,
        namespace: namespace.clone(),
        lease_name: lease_name.clone(),
    });

    tokio_runtime.block_on(async {
        if let Err(e) = controller.reconcile().await {
            tracing::error!("Initial reconcile error: {}", e);
        }
        proxy_log
            .push(ProxyLogEntry::config_reload(format!(
                "started pertisk-proxy-ingress {}",
                env!("PERTISK_PROXY_VERSION")
            )))
            .await;
    });

    let sessions = api::new_sessions();
    let http01_store = Arc::new(Http01ChallengeStore::new());
    let admin_state = api::build_ingress_state(
        Arc::clone(&router),
        Arc::clone(&cert_store),
        ingress_env.clone(),
        runtime_cfg.clone(),
        Some(client.clone()),
        controller_config.ingress_class.clone(),
        controller_config.gateway_class.clone(),
        controller_config.gateway_api_enabled,
        leader_election_state,
        Arc::clone(&runtime_config),
        Some(sessions),
        Arc::clone(&http01_store),
        Arc::clone(&proxy_log),
        Arc::clone(&proxy_log_enabled),
        access_log.clone(),
        certs_dir,
        metrics.clone(),
        db,
    );

    let management_addr = api::management_addr();
    tokio_runtime.spawn(async move {
        if let Err(err) = api::serve(admin_state, management_addr).await {
            tracing::error!(error = %err, "management API stopped");
        }
    });

    if crate::metrics::metrics_enabled_from_env() {
        let metrics_addr = crate::metrics::metrics_addr_from_env();
        let metrics_for_server = metrics.clone();
        tokio_runtime.spawn(async move {
            if let Err(err) =
                crate::metrics::start_metrics_server(metrics_addr, metrics_for_server).await
            {
                tracing::error!(error = %err, "metrics server stopped");
            }
        });
        info!(
            "Metrics server listening on http://{}/metrics",
            metrics_addr
        );
    }

    {
        let controller = Arc::clone(&controller);
        tokio_runtime.spawn(async move {
            controller.run_watches().await;
        });
    }
    {
        let controller = Arc::clone(&controller);
        tokio_runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                if let Err(e) = controller.reconcile().await {
                    tracing::error!("Reconcile error: {}", e);
                }
            }
        });
    }

    if let (Ok(cert), Ok(key)) = (
        ingress_env.server.tls_cert_path(),
        ingress_env.server.tls_key_path(),
    ) {
        cert_store.set_global_fallback(cert.into(), key.into()).ok();
    }

    if ingress_env.server.enable_h3 {
        let h3_listen = ingress_env.server.h3_udp_listen.clone();
        let router_h3 = Arc::clone(&router);
        let cert_store_h3 = Arc::clone(&cert_store);
        let runtime_cfg_h3 = runtime_cfg.clone();
        let metrics_h3 = metrics.clone();
        let access_log_h3 = access_log.clone();
        tokio_runtime.spawn(async move {
            let mut logged_wait = false;
            loop {
                if cert_store_h3.has_any_cert() {
                    let config = H3Config::new(h3_listen.clone());
                    if let Err(err) = h3::run(
                        Arc::clone(&router_h3),
                        config,
                        Arc::clone(&cert_store_h3),
                        &runtime_cfg_h3,
                        metrics_h3.clone(),
                        access_log_h3.clone(),
                    )
                    .await
                    {
                        tracing::error!(error = %err, udp = %h3_listen, "HTTP/3 listener stopped");
                    }
                    break;
                }
                if !logged_wait {
                    tracing::warn!(
                        "HTTP/3 delayed: no certificates in store yet (waiting for Ingress TLS secrets)"
                    );
                    logged_wait = true;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
    }

    // Bind HTTPS with SNI callbacks even when CertStore is empty. cert-manager often
    // creates the Ingress before the TLS Secret exists; Pingora cannot add :443 later.
    info!("HTTPS SNI listener enabled in ingress mode (certificates may arrive after Ingress)");
    server::run(
        &ingress_env.server,
        router,
        cert_store,
        false,
        false,
        true,
        &runtime_cfg,
        None,
        None,
        proxy_log,
        proxy_log_enabled,
        access_log,
        metrics,
    )
}
