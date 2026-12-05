mod config;
mod key_rotation;
mod metadata;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use self::config::Config;
use crate::http::{
    AdminSessions, RequestId, appearance_routes, artifact_routes, bot_control_routes,
    bot_rule_routes, bot_service_routes, delivery_routes, device_path_routes, editor_routes,
    inventory_routes, lineup_routes, maa_archive_routes, maa_catalog_routes, maa_image_routes,
    maintenance_routes, mqtt_routes, notification_routes, operations_routes, quick_test_routes,
    serve_frontend, target_device_routes, task_media_routes, terminal_blob_routes, terminal_routes,
    work_routes,
};
use crate::inventory::ComponentInventory;
use crate::lineup;
use crate::media;
use crate::notification;
use crate::outbox;
use crate::retained_logs::{Level, LocalLog, RetainedWriter, run_receiver};
use crate::scheduler;
use crate::storage::{Storage, StorageError};

const P0_SCHEMA_HEAD: &str = "20261204_0090";
// Leave ten seconds of the Compose grace period for runtime teardown.
const STOP_BUDGET: Duration = Duration::from_secs(380);

type RunResult = Result<(), &'static str>;

#[derive(Clone, Copy, Default)]
struct Dependencies {
    database: bool,
    storage: bool,
    mqtt: bool,
}

impl Dependencies {
    fn ready(self) -> bool {
        self.database && self.storage && self.mqtt
    }

    fn json(self) -> Value {
        fn status(ready: bool) -> Value {
            if ready {
                json!({"status": "ready"})
            } else {
                json!({"status": "not_ready", "reason": "dependency_unavailable"})
            }
        }
        json!({
            "postgresql": status(self.database),
            "s3": status(self.storage),
            "mqtt": status(self.mqtt),
        })
    }
}

#[derive(Clone)]
struct AppState {
    service: Arc<str>,
    version: Arc<str>,
    environment: Arc<str>,
    admin: Arc<AdminSessions>,
    dependencies: watch::Receiver<Dependencies>,
    initialized: Arc<AtomicBool>,
}

pub async fn initialize_storage() -> RunResult {
    let storage = config::storage(config::timeout()?)?;
    let mut delay = Duration::from_millis(200);
    for attempt in 0..30 {
        match storage.ensure_bucket().await {
            Ok(()) => return Ok(()),
            Err(StorageError::Rejected) => return Err("S3 initialization rejected"),
            Err(StorageError::Unavailable) if attempt == 29 => return Err("S3 unavailable"),
            Err(StorageError::Unavailable) => backoff(&mut delay).await,
        }
    }
    Err("S3 unavailable")
}

pub async fn healthcheck() -> RunResult {
    let address = config::http_address()?;
    let host = if address.is_ipv4() {
        "127.0.0.1"
    } else {
        "[::1]"
    };
    let url = format!(
        "http://{host}:{}/api/v1/system/health/ready",
        address.port()
    );
    let result = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| "cannot initialize health probe")?
        .get(url)
        .send()
        .await;
    if result.is_ok_and(|response| response.status() == StatusCode::OK) {
        Ok(())
    } else {
        Err("platform not ready")
    }
}

pub async fn serve() -> RunResult {
    let config = Config::from_env()?;
    serve_config(config, stop_signal()?).await
}

async fn serve_config(config: Config, stop_signal: impl Future<Output = RunResult>) -> RunResult {
    let mut writer = RetainedWriter::open(config.logs.clone())
        .map_err(|_| "cannot open retained log directory")?;
    writer
        .prepare_segment(Utc::now())
        .map_err(|_| "cannot write retained log directory")?;
    let udp = UdpSocket::bind(config.udp)
        .await
        .map_err(|_| "cannot bind retained log listener")?;
    let tcp = TcpListener::bind(config.http)
        .await
        .map_err(|_| "cannot bind HTTP listener")?;
    let (stop, shutdown) = watch::channel(false);
    let (send_logs, local_logs) = mpsc::channel(128);
    let _ = send_logs.try_send(LocalLog {
        occurred_at: Utc::now(),
        level: Level::Info,
        message: "platform_starting".to_owned(),
    });
    let (health, dependencies) = watch::channel(Dependencies::default());
    let admin = Arc::new(config.admin);
    let state = AppState {
        service: config.service.into(),
        version: config.version.into(),
        environment: config.environment.into(),
        admin: admin.clone(),
        dependencies,
        initialized: Arc::new(AtomicBool::new(false)),
    };
    let inventory = ComponentInventory::new(config.database.clone(), config.component_host.clone());
    let releases =
        crate::component_releases::Releases::new(config.database.clone(), config.storage.clone());
    let release_host = config.component_host.clone();
    let bot_updates = crate::bot_updates::BotUpdates::new(
        releases.clone(),
        config.component_host.clone(),
        config.qq_runtime_version,
        config.qq_runtime_digest,
    )?;
    let linux_releases =
        crate::linux_releases::LinuxReleases::new(config.database.clone(), config.storage.clone());
    let terminal_maintenance = crate::terminal_maintenance::TerminalMaintenance::new(
        config.database.clone(),
        linux_releases.clone(),
        config.terminal_hosts,
    );
    let component_operations = crate::component_operations::Operations::new(
        config.database.clone(),
        releases.clone(),
        terminal_maintenance.clone(),
        config.component_host.clone(),
        &config.component_status_key,
    );
    let (artifacts, artifact_workers) =
        artifact_routes(config.database.clone(), config.storage.clone());
    let request_tasks = TaskTracker::new();
    let archive_shutdown = CancellationToken::new();
    let image_slots = Arc::new(Semaphore::new(2));
    let lineup_catalog = Arc::new(lineup::Catalog::load(&lineup::asset_directory())?);
    let lexicon = Arc::new(crate::notification::review::lexicon::Service::default());
    let mut app = operations_routes(admin.clone(), config.logs)
        .merge(appearance_routes(config.storage.clone(), admin.clone()))
        .merge(inventory_routes(admin.clone(), inventory))
        .merge(crate::http::bot_update_routes(admin.clone(), bot_updates))
        .merge(crate::http::bot_proxy_routes(
            admin.clone(),
            config.database.clone(),
            config.bot_proxy.with_logs(send_logs.clone()),
        ))
        .merge(crate::http::linux_release_routes(
            admin.clone(),
            linux_releases.clone(),
        ))
        .merge(crate::http::component_operation_routes(
            admin.clone(),
            component_operations.clone(),
        ))
        .merge(crate::http::component_release_routes(
            admin.clone(),
            releases.clone(),
            config.component_host,
        ))
        .merge(editor_routes(
            config.database.clone(),
            config.editor,
            admin.clone(),
            config.browser_origins,
            shutdown.clone(),
            request_tasks.clone(),
        ))
        .merge(terminal_routes(config.database.clone(), admin.clone()))
        .merge(device_path_routes(config.database.clone(), admin.clone()))
        .merge(target_device_routes(config.database.clone(), admin.clone()))
        .merge(work_routes(config.database.clone(), admin.clone()))
        .merge(lineup_routes(
            config.database.clone(),
            config.storage.clone(),
            admin.clone(),
            lineup_catalog.clone(),
            image_slots.clone(),
            request_tasks.clone(),
        ))
        .merge(maa_catalog_routes(config.database.clone(), admin.clone()))
        .merge(maa_image_routes(
            config.database.clone(),
            config.storage.clone(),
            admin.clone(),
            image_slots,
            request_tasks.clone(),
        ))
        .merge(maa_archive_routes(
            config.database.clone(),
            config.storage.clone(),
            admin.clone(),
            request_tasks.clone(),
            archive_shutdown.clone(),
        ))
        .merge(quick_test_routes(
            config.database.clone(),
            config.storage.clone(),
            admin.clone(),
        ))
        .merge(task_media_routes(
            config.database.clone(),
            config.storage.clone(),
            admin.clone(),
        ))
        .merge(notification_routes(
            config.database.clone(),
            admin.clone(),
            config.notifications.cipher.clone(),
            lexicon.clone(),
        ))
        .merge(bot_control_routes(admin.clone(), config.bot_control))
        .merge(bot_service_routes(
            config.database.clone(),
            admin.clone(),
            config.notifications.cipher.clone(),
            config.bot_network,
        ))
        .merge(crate::http::terminal_maintenance_routes(
            admin.clone(),
            terminal_maintenance.clone(),
        ))
        .merge(maintenance_routes(admin, config.database.clone()))
        .merge(terminal_blob_routes(
            config.database.clone(),
            config.storage.clone(),
        ))
        .merge(bot_rule_routes(
            config.database.clone(),
            config.notifications.cipher.clone(),
            lexicon,
        ))
        .merge(delivery_routes(
            config.database.clone(),
            config.permit_signer,
            lineup_catalog,
        ))
        .merge(mqtt_routes(
            config.database.clone(),
            config.mqtt.clone(),
            config.mqtt_session,
        ))
        .merge(artifacts)
        .merge(
            Router::new()
                .route("/api/v1/system/health/live", get(live))
                .route("/api/v1/system/health/ready", get(ready))
                .route("/api/v1/system/info", get(metadata::info))
                .route("/api/v1/system/modules", get(metadata::modules))
                .with_state(state.clone()),
        );
    if let Some(frontend) = config.frontend {
        app = serve_frontend(app, frontend)?;
    }
    let app = app.layer(middleware::from_fn_with_state(state.clone(), request_state));
    let mut http_shutdown = shutdown.clone();
    let mut init_shutdown = shutdown.clone();
    let mut tasks = JoinSet::new();
    let artifact_shutdown = shutdown.clone();
    let artifact_logs = send_logs.clone();
    tasks.spawn(async move {
        artifact_workers.run(artifact_shutdown, artifact_logs).await;
        Ok(())
    });
    let (worker_ready, worker_start) = watch::channel(false);
    let terminal_maintenance_start = worker_start.clone();
    let terminal_maintenance_shutdown = shutdown.clone();
    let terminal_maintenance_logs = send_logs.clone();
    tasks.spawn(async move {
        terminal_maintenance
            .run(
                terminal_maintenance_start,
                terminal_maintenance_shutdown,
                terminal_maintenance_logs,
            )
            .await;
        Ok(())
    });
    let operations_start = worker_start.clone();
    let operations_shutdown = shutdown.clone();
    let operations_logs = send_logs.clone();
    tasks.spawn(async move {
        component_operations
            .run(operations_start, operations_shutdown, operations_logs)
            .await;
        Ok(())
    });
    let release_start = worker_start.clone();
    let release_shutdown = shutdown.clone();
    let release_logs = send_logs.clone();
    tasks.spawn(async move {
        releases
            .run_verification(
                linux_releases,
                release_host,
                release_start,
                release_shutdown,
                release_logs,
            )
            .await;
        Ok(())
    });
    let terminal_start = worker_start.clone();
    let terminal_shutdown = shutdown.clone();
    let terminal_pool = config.database.clone();
    let terminal_logs = send_logs.clone();
    tasks.spawn(async move {
        crate::terminals::run_health(
            terminal_pool,
            config.heartbeat_timeout,
            terminal_start,
            terminal_shutdown,
            terminal_logs,
        )
        .await;
        Ok(())
    });
    let notification_start = worker_start.clone();
    let notification_shutdown = shutdown.clone();
    let notification_pool = config.database.clone();
    let notification_storage = config.storage.clone();
    let notification_interval = config.worker_interval;
    // Keep the database lease alive until the complete runtime has drained.
    let key_fence = Arc::new(key_rotation::Fence::new(
        config.notifications.cipher.key_id.clone(),
    ));
    let notification_config = config.notifications;
    let notification_logs = send_logs.clone();
    tasks.spawn(async move {
        notification::run(
            notification_pool,
            notification_storage,
            notification_config,
            notification_interval,
            notification_start,
            notification_shutdown,
            notification_logs,
        )
        .await;
        Ok(())
    });
    let outbox_start = worker_start.clone();
    let outbox_shutdown = shutdown.clone();
    let outbox_pool = config.database.clone();
    let outbox_broker = config.mqtt.clone();
    let outbox_interval = config.worker_interval;
    let outbox_logs = send_logs.clone();
    tasks.spawn(async move {
        outbox::run(
            outbox_pool,
            outbox_broker,
            outbox_interval,
            outbox_start,
            outbox_shutdown,
            outbox_logs,
        )
        .await;
        Ok(())
    });
    let scheduler_start = worker_start.clone();
    let scheduler_shutdown = shutdown.clone();
    let scheduler_pool = config.database.clone();
    let scheduler_interval = config.worker_interval;
    let scheduler_logs = send_logs.clone();
    tasks.spawn(async move {
        scheduler::run(
            scheduler_pool,
            scheduler_interval,
            scheduler_start,
            scheduler_shutdown,
            scheduler_logs,
        )
        .await;
        Ok(())
    });
    let media_pool = config.database.clone();
    let media_storage = config.storage.clone();
    let media_shutdown = shutdown.clone();
    let media_logs = send_logs.clone();
    tasks.spawn(async move {
        media::run(
            media_pool,
            media_storage,
            worker_start,
            media_shutdown,
            media_logs,
        )
        .await;
        Ok(())
    });
    tasks.spawn(async move {
        run_receiver(udp, writer, local_logs, shutdown)
            .await
            .map_err(|_| "retained log receiver failed")
    });
    tasks.spawn(async move {
        axum::serve(tcp, app.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                let _ = http_shutdown.changed().await;
            })
            .await
            .map_err(|_| "HTTP listener failed")?;
        request_tasks.close();
        request_tasks.wait().await;
        Ok(())
    });
    let initialized = state.initialized.clone();
    let readiness_fence = key_fence.clone();
    tasks.spawn(async move {
        let run = maintain_dependencies(
            config.database,
            config.storage,
            (&config.mqtt.host, config.mqtt.port),
            config.timeout,
            health,
            initialized,
            worker_ready,
            send_logs.clone(),
            readiness_fence,
        );
        let result = tokio::select! {
            result = run => result,
            _ = init_shutdown.changed() => Ok(()),
        };
        if let Err(reason) = result {
            let _ = send_logs.try_send(LocalLog {
                occurred_at: Utc::now(),
                level: Level::Error,
                message: reason.to_owned(),
            });
        }
        result
    });
    let result = tokio::select! {
        result = stop_signal => result,
        result = tasks.join_next() => match result {
            Some(Ok(Err(error))) => Err(error),
            Some(Err(_)) => Err("platform task failed"),
            _ => Err("platform task stopped unexpectedly"),
        },
    };

    state.initialized.store(false, Ordering::Release);
    stop.send_replace(true);
    archive_shutdown.cancel();
    let joined = timeout(STOP_BUDGET, async {
        let mut outcome = Ok(());
        while let Some(task) = tasks.join_next().await {
            outcome = outcome.and(
                task.map_err(|_| "platform task failed")
                    .and_then(|value| value),
            );
        }
        outcome
    })
    .await
    .map_err(|_| "platform shutdown exceeded its deadline")?;
    drop(key_fence);
    result.and(joined)
}

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/platform_runtime.rs"]
mod platform_runtime_tests;

async fn maintain_dependencies(
    database: PgPool,
    storage: Storage,
    broker: (&str, u16),
    deadline: Duration,
    health: watch::Sender<Dependencies>,
    initialized: Arc<AtomicBool>,
    worker_ready: watch::Sender<bool>,
    logs: mpsc::Sender<LocalLog>,
    key_fence: Arc<key_rotation::Fence>,
) -> RunResult {
    let mut delay = Duration::from_millis(200);
    let mut started = false;
    loop {
        let (db, s3, mqtt) = tokio::join!(
            database_ready(&database, deadline),
            async {
                if started {
                    storage.check().await
                } else {
                    storage.ensure_bucket().await
                }
            },
            timeout(deadline, TcpStream::connect(broker)),
        );
        let database_ready = db?;
        let fenced = key_fence.ready(&database, deadline, database_ready).await?;
        let snapshot = Dependencies {
            database: database_ready && fenced,
            storage: match s3 {
                Ok(()) => true,
                Err(StorageError::Unavailable) => false,
                Err(StorageError::Rejected) if started => false,
                Err(StorageError::Rejected) => return Err("S3 initialization rejected"),
            },
            mqtt: matches!(mqtt, Ok(Ok(_))),
        };
        health.send_replace(snapshot);
        if !started && snapshot.ready() {
            started = true;
            initialized.store(true, Ordering::Release);
            worker_ready.send_replace(true);
            let _ = logs.try_send(LocalLog {
                occurred_at: Utc::now(),
                level: Level::Info,
                message: "platform_ready".to_owned(),
            });
        }
        if started {
            tokio::time::sleep(Duration::from_secs(5)).await;
        } else {
            backoff(&mut delay).await;
        }
    }
}

async fn database_ready(pool: &PgPool, deadline: Duration) -> Result<bool, &'static str> {
    match timeout(
        deadline,
        sqlx::query_scalar::<_, String>("SELECT version_num FROM alembic_version").fetch_all(pool),
    )
    .await
    {
        Ok(Ok(versions)) if versions.as_slice() == [P0_SCHEMA_HEAD] => Ok(true),
        Ok(Ok(_)) => Err("database Alembic revision differs from the platform schema"),
        Ok(Err(sqlx::Error::Database(error))) => match error.code().as_deref() {
            Some("42P01") => Err("database Alembic revision is missing"),
            Some(code) if code.starts_with("28") || code == "3D000" || code == "42501" => {
                Err("database credentials, database name or schema access rejected")
            }
            _ => Ok(false),
        },
        _ => Ok(false),
    }
}

async fn backoff(delay: &mut Duration) {
    tokio::time::sleep(*delay).await;
    *delay = (*delay * 2).min(Duration::from_secs(5));
}

fn stop_signal() -> Result<impl Future<Output = RunResult>, &'static str> {
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| "cannot install SIGTERM handler")?;
    Ok(async move {
        #[cfg(unix)]
        tokio::select! {
            _ = sigterm.recv() => Ok(()),
            result = tokio::signal::ctrl_c() => result.map_err(|_| "interrupt handler failed"),
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c()
            .await
            .map_err(|_| "interrupt handler failed")
    })
}

fn health_path(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/system/health/live" | "/api/v1/system/health/ready"
    )
}

async fn request_state(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let id = request
        .headers()
        .get("x-request-id")
        .filter(|value| !value.is_empty() && value.len() <= 128 && value.to_str().is_ok())
        .cloned()
        .unwrap_or_else(|| {
            HeaderValue::from_str(&Uuid::new_v4().to_string()).expect("UUID header")
        });
    let admitted = request.method() == Method::GET && health_path(request.uri().path());
    request.extensions_mut().insert(RequestId(id.clone()));
    let mut response = if admitted || state.initialized.load(Ordering::Acquire) {
        next.run(request).await
    } else {
        crate::http::reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "code": "platform_unavailable", "message": "platform_unavailable",
            }),
        )
    };
    response.headers_mut().insert("x-request-id", id);
    response
}

fn may_probe(
    state: &AppState,
    peer: SocketAddr,
    headers: &axum::http::HeaderMap,
) -> Result<(), Response> {
    if peer.ip().is_loopback() {
        Ok(())
    } else {
        crate::http::require_admin(&state.admin, headers)
    }
}

async fn live(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(id): Extension<RequestId>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(response) = may_probe(&state, peer, &headers) {
        return response;
    }
    crate::http::reply(
        StatusCode::OK,
        json!({
            "status": "alive", "service": &*state.service, "version": &*state.version,
            "request_id": id.0.to_str().unwrap_or_default(),
        }),
    )
}

async fn ready(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(id): Extension<RequestId>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(response) = may_probe(&state, peer, &headers) {
        return response;
    }
    let snapshot = *state.dependencies.borrow();
    let ready = snapshot.ready() && state.initialized.load(Ordering::Acquire);
    (
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(json!({
            "status": if ready { "ready" } else { "not_ready" },
            "dependencies": snapshot.json(), "request_id": id.0.to_str().unwrap_or_default(),
        })),
    )
        .into_response()
}
