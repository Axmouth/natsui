mod access;
mod auth;
mod backlog;
mod base_path;
mod buckets;
mod connection;
mod crypto;
mod deployment;
mod doctor;
mod editing;
mod events;
mod https;
mod incidents;
mod managed;
mod messages;
mod monitoring;
mod native_tools;
mod nats_login;
#[cfg(test)]
mod nats_login_tests;
mod oidc;
mod operations;
mod profiles;
mod resources;
mod reviews;
#[cfg(test)]
mod security_tests;
mod simulation;
mod store;
mod telemetry;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use telemetry::Snapshot;
use tokio::sync::RwLock;

#[derive(Clone)]
struct App {
    auth: auth::Auth,
    editor: editing::Editor,
    db: store::Database,
    current: Arc<RwLock<Snapshot>>,
    nats: Arc<RwLock<Option<async_nats::Client>>>,
    monitor: monitoring::Monitor,
    demo: bool,
    prefix: String,
    // Other accounts reached through ADMIN-style imports at $JS.<account>.API
    accounts: Arc<Vec<String>>,
    scope: String,
    connection: Option<connection::Config>,
    settings_cache: Arc<RwLock<store::Settings>>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    crypto::install();
    let args: Vec<String> = std::env::args().collect();
    if matches!(
        args.get(1).map(String::as_str),
        Some("--init-auth" | "--init-auth-if-missing")
    ) {
        if args.len() != 3 {
            return Err("Usage: natsui --init-auth PATH".into());
        }
        if args[1] == "--init-auth-if-missing" {
            auth::initialize_if_missing(std::path::Path::new(&args[2]))?;
        } else {
            auth::initialize(std::path::Path::new(&args[2]))?;
        }
        println!(
            "Dashboard access key ready. Keep the file private. Set NATSUI_AUTH_TOKEN_FILE to its path."
        );
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("login") {
        if args.len() > 2 {
            return Err("Usage: natsui login".into());
        }
        return auth::login_link(
            std::env::var("NATSUI_PORT")
                .unwrap_or("4321".into())
                .parse()?,
        )
        .await;
    }
    if args.get(1).map(String::as_str) == Some("doctor") {
        std::process::exit(doctor::run(&args[2..]).await);
    }
    if args.get(1).map(String::as_str) == Some("healthcheck") {
        if args.len() != 2 {
            return Err("Usage: natsui healthcheck".into());
        }
        let (status, _) = https::local_request(deployment::port()?, "/healthz", None).await?;
        if !status.is_success() {
            return Err("Dashboard health check failed".into());
        }
        return Ok(());
    }
    let auth = auth::Auth::from_env()?;
    let https = https::Configuration::from_env()?;
    managed::initialize()?;
    let session_only = auth.nats_policy().session_only;
    let demo = std::env::args().any(|a| a == "--demo");
    if demo && session_only {
        return Err("Session-only mode requires real NATS login".into());
    }
    let port = deployment::port()?;
    let bind = if deployment::flag("NATSUI_CONTAINER")? {
        [0, 0, 0, 0]
    } else {
        [127, 0, 0, 1]
    };
    let address = SocketAddr::new(IpAddr::from(bind), port);
    let domain = deployment::domain()?;
    let scope = std::env::var("NATSUI_PROFILE").unwrap_or("Local NATS".into());
    let dir = std::env::var("NATSUI_DATA_DIR").unwrap_or("data".into());
    let persistent = !session_only || store::Database::writable(&dir);
    let db = if persistent {
        store::Database::open(&dir)?
    } else {
        println!(
            "Dashboard storage: memory only ({dir} is not writable). Settings and dashboard users reset on restart."
        );
        store::Database::memory()?
    };
    auth.open_users(persistent.then(|| std::path::Path::new(&dir)))?;
    if let Some(path) = std::env::var_os("NATSUI_ACCESS_POLICY_FILE") {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(65537)
            .read_to_end(&mut bytes)?;
        auth.configure_policy(&bytes)?;
    }
    if let Ok(origin) = std::env::var("NATSUI_PUBLIC_URL") {
        auth.configure_origin(&origin)?;
    }
    let base: Arc<str> = base_path::from_origin(auth.origin().as_ref()).into();
    oidc::initialize(&auth)?;
    tokio::spawn(auth.clone().expire_sessions());
    let settings_cache = Arc::new(RwLock::new(db.settings().await?));
    let connection = if demo {
        None
    } else {
        Some(connection::Config::from_env()?)
    };
    let binding = if let Some(config) = &connection {
        if session_only {
            config.validate_session_only()?;
        }
        config.options().await?;
        config.binding(&domain)?
    } else {
        "simulation-v1".into()
    };
    db.bind_profile(
        &scope,
        demo,
        &binding,
        std::env::var("NATSUI_ADOPT_LEGACY_PROFILE").as_deref() == Ok("1"),
    )
    .await?;
    let monitor = if session_only {
        monitoring::Monitor::new("")?
    } else {
        monitoring::Monitor::from_env()?
    };
    if !demo && !session_only {
        tokio::spawn(monitor.clone().collect());
    }
    let allow_writes = deployment::flag("NATSUI_ALLOW_WRITES")? && !demo;
    println!(
        "Dashboard authentication: {}",
        if auth.enabled() {
            if auth.nats_policy().enabled {
                "NATS login enabled"
            } else {
                "dashboard login required"
            }
        } else {
            "disabled, trusted local access"
        }
    );
    let app = App {
        auth,
        editor: editing::Editor::new(allow_writes),
        connection,
        settings_cache,
        monitor,
        db,
        current: Arc::new(RwLock::new(Snapshot::unavailable(
            "Connecting to NATS",
            &scope,
        ))),
        nats: Arc::new(RwLock::new(None)),
        demo,
        prefix: if domain.is_empty() {
            "$JS.API".into()
        } else {
            format!("$JS.{domain}.API")
        },
        accounts: Arc::new(deployment::accounts()?),
        scope,
    };
    if !session_only {
        tokio::spawn(collect(app.clone()));
        tokio::spawn(incidents::collect(app.clone()));
    }
    let router = profiles::router(app, persistent.then_some(dir.as_str())).await?;
    let router =
        axum::ServiceExt::<axum::extract::Request>::into_make_service(tower::Layer::layer(
            &axum::middleware::from_fn_with_state(base, base_path::serve),
            router,
        ));
    let listener = tokio::net::TcpListener::bind(address).await?;
    println!(
        "natsui: {}://{address} ({})",
        if https.is_some() { "https" } else { "http" },
        if demo {
            "DEMO simulation"
        } else {
            if allow_writes {
                "live, reviewed NATS edits enabled"
            } else {
                "live, read-only NATS"
            }
        }
    );
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    if let Some(tls) = https {
        axum::serve(tls.listener(listener), router)
            .with_graceful_shutdown(shutdown)
            .await?;
    } else {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
fn router(app: App) -> Router {
    application_routes(app.clone())
        .layer(axum::middleware::from_fn_with_state(
            app.auth.clone(),
            auth::guard,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.auth,
            network_request,
        ))
}
fn application_routes(app: App) -> Router {
    Router::new()
        .route("/login", get(auth::page))
        .route(
            "/login.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/login.js"),
                )
            }),
        )
        .route(
            "/api/auth/login",
            axum::routing::post(auth::login).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/auth/ticket",
            axum::routing::post(auth::ticket).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/auth/exchange",
            axum::routing::post(auth::exchange).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/users",
            get(auth::users)
                .post(auth::create_user)
                .layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/users/{id}",
            axum::routing::post(auth::change_user)
                .layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route("/api/auth/me", get(auth::me))
        .route(
            "/managed.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/managed.js"),
                )
            }),
        )
        .route("/api/managed", get(managed::nodes))
        .route("/api/managed/{id}/status", get(managed::status))
        .route(
            "/api/managed/{id}/preview",
            axum::routing::post(managed::preview)
                .layer(axum::extract::DefaultBodyLimit::max(65536)),
        )
        .route(
            "/api/managed/{id}/apply",
            axum::routing::post(managed::apply).layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route(
            "/profiles.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/profiles.js"),
                )
            }),
        )
        .route(
            "/api/operations/preview",
            axum::routing::post(operations::preview)
                .layer(axum::extract::DefaultBodyLimit::max(131072)),
        )
        .route(
            "/api/operations/apply",
            axum::routing::post(operations::apply)
                .layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route(
            "/capabilities.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/capabilities.js"),
                )
            }),
        )
        .route(
            "/operations.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/operations.js"),
                )
            }),
        )
        .route(
            "/buckets.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/buckets.js"),
                )
            }),
        )
        .route("/api/buckets", get(buckets::buckets))
        .route("/api/buckets/{kind}/{bucket}", get(buckets::keys))
        .route("/api/buckets/{kind}/{bucket}/entry", get(buckets::entry))
        .route(
            "/access.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/access.js"),
                )
            }),
        )
        .route("/api/auth/logout", axum::routing::post(auth::logout))
        .route(
            "/",
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/app.js"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css")],
                    include_str!("../web/style.css"),
                )
            }),
        )
        .route(
            "/fibril.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css")],
                    include_str!("../web/fibril.css"),
                )
            }),
        )
        .route(
            "/kitten.svg",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/svg+xml")],
                    include_str!("../web/kitten.svg"),
                )
            }),
        )
        .route(
            "/demo.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/demo.js"),
                )
            }),
        )
        .route(
            "/trends.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/trends.js"),
                )
            }),
        )
        .route(
            "/workspace-extras.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/workspace-extras.js"),
                )
            }),
        )
        .route("/api/nodes/{index}/connections", get(node_connections))
        .route("/api/snapshot", get(snapshot))
        .route("/api/events", get(events::updates))
        .route(
            "/oidc-complete.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    "location.replace('/');",
                )
            }),
        )
        .route("/api/auth/oidc", get(oidc::available))
        .route("/api/auth/oidc/start", get(oidc::start))
        .route("/api/auth/oidc/callback", get(oidc::callback))
        .route("/api/history", get(history))
        .route("/api/history/window", get(history_window))
        .route("/api/history/backlog", get(backlog_history))
        .route("/api/activity", get(activity))
        .route("/api/watch", get(native_tools::watch))
        .route("/api/session", get(native_tools::session_info))
        .route(
            "/api/session/monitoring",
            axum::routing::post(native_tools::set_monitoring)
                .layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route(
            "/diagnostics.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/diagnostics.js"),
                )
            }),
        )
        .route(
            "/session-tools.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/session-tools.js"),
                )
            }),
        )
        .route("/api/incidents", get(incident_history))
        .route("/api/monitoring/{kind}", get(monitor_inventory))
        .route("/api/editing", get(editing::capabilities))
        .route("/api/config", get(editing::read))
        .route("/api/config/preview", axum::routing::post(editing::preview))
        .route("/api/config/apply", axum::routing::post(editing::apply))
        .route(
            "/editing.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/editing.js"),
                )
            }),
        )
        .route("/api/settings", get(settings).put(save_settings))
        .route("/api/messages/{stream}/{sequence}", get(messages::message))
        .route("/api/records/{stream}", get(messages::browse))
        .route("/api/latest/{stream}", get(messages::latest))
        .route("/api/subjects/{stream}", get(messages::subjects))
        .route(
            "/subjects.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/subjects.js"),
                )
            }),
        )
        .route(
            "/workspace.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/workspace.js"),
                )
            }),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readiness))
        .with_state(app)
}

#[cfg(test)]
async fn local_request(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    network_request(State(auth::Auth::disabled()), request, next).await
}
// The configured origin is authoritative. Forwarded headers never expand the trusted host set.
async fn network_request(
    State(auth): State<auth::Auth>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let name = host.split(':').next().unwrap_or("");
    let public = auth.origin();
    let expected = if let Some(url) = &public {
        let serialized = url.origin().ascii_serialization();
        let authority = serialized.strip_prefix("https://").unwrap();
        let local_cli = (name == "localhost" || name == "127.0.0.1")
            && matches!(
                request.uri().path(),
                "/api/auth/ticket" | "/healthz" | "/readyz"
            );
        if host != authority && !local_cli {
            return StatusCode::FORBIDDEN.into_response();
        }
        if local_cli {
            format!("http://{host}")
        } else {
            url.origin().ascii_serialization()
        }
    } else {
        if name != "127.0.0.1" && name != "localhost" {
            return StatusCode::FORBIDDEN.into_response();
        }
        format!("http://{host}")
    };
    if let Some(origin) = request.headers().get(header::ORIGIN)
        && origin.to_str().ok() != Some(expected.as_str())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    if public.is_some() {
        response.headers_mut().insert(
            "strict-transport-security",
            "max-age=31536000".parse().unwrap(),
        );
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert("referrer-policy", "no-referrer".parse().unwrap());
    response
        .headers_mut()
        .insert("x-content-type-options", "nosniff".parse().unwrap());
    response.headers_mut().insert("content-security-policy", "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'".parse().unwrap());
    response
}

async fn snapshot(State(app): State<App>) -> Json<Value> {
    let mut state = app.current.read().await.clone();
    for consumer in &mut state.consumers {
        consumer["natsui_configuration"] =
            json!(resources::configuration_identity(&consumer["config"]));
    }
    let settings = match app.db.settings().await {
        Ok(settings) => {
            *app.settings_cache.write().await = settings.clone();
            settings
        }
        Err(_) => app.settings_cache.read().await.clone(),
    };
    Json(
        json!({"snapshot": state, "summary": telemetry::summarize(&state, settings.backlog_threshold), "settings": settings, "monitoring": app.monitor.current.read().await.clone(), "dashboard":{"auth_enabled":app.auth.enabled(),"writes_enabled":app.editor.allowed && !app.demo,"version":env!("CARGO_PKG_VERSION"),"storage":app.db.health()}}),
    )
}
async fn readiness(State(app): State<App>) -> (StatusCode, Json<Value>) {
    let state = app.current.read().await;
    let health = app.db.health();
    if app.auth.nats_policy().session_only {
        let ready = health["status"] == "ok";
        return (
            if ready {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            },
            Json(
                json!({"ready":ready,"collection":"on_sign_in","storage":health,"version":env!("CARGO_PKG_VERSION")}),
            ),
        );
    }

    let interval = app.settings_cache.read().await.refresh_seconds;
    let fresh = telemetry::now().saturating_sub(state.observed_at) <= interval * 3 + 20;
    let ready = state.status == "complete" && fresh && health["status"] == "ok";
    (
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(
            json!({"ready":ready,"collection":state.status,"fresh":fresh,"storage":health,"version":env!("CARGO_PKG_VERSION")}),
        ),
    )
}
async fn node_connections(
    State(app): State<App>,
    Path(index): Path<usize>,
) -> Result<Json<Value>, (StatusCode, String)> {
    app.monitor
        .connections(index)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))
}
#[derive(serde::Deserialize)]
struct HistoryWindow {
    from: u64,
    to: u64,
}
async fn history_window(
    State(app): State<App>,
    Query(query): Query<HistoryWindow>,
) -> Result<Json<Value>, (StatusCode, String)> {
    if query.from >= query.to || query.to - query.from > 21600 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Choose a time window of at most six hours".into(),
        ));
    }
    app.db
        .history_window(&app.scope, app.demo, query.from, query.to)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))
}
async fn backlog_history(
    State(app): State<App>,
    Query(query): Query<HistoryWindow>,
) -> Result<Json<Value>, (StatusCode, String)> {
    app.db
        .backlog_history(&app.scope, app.demo, query.from, query.to)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))
}
async fn history(State(app): State<App>) -> Result<Json<Value>, (StatusCode, String)> {
    app.db
        .history(&app.scope, app.demo)
        .await
        .map(Json)
        .map_err(db_error)
}
#[derive(serde::Deserialize)]
struct InventoryQuery {
    #[serde(default)]
    page: usize,
}
async fn monitor_inventory(
    State(app): State<App>,
    Path(kind): Path<String>,
    Query(query): Query<InventoryQuery>,
) -> Result<Json<Value>, (StatusCode, String)> {
    if query.page > 10000 || !["connections", "subscriptions", "routes"].contains(&kind.as_str()) {
        return Err((StatusCode::BAD_REQUEST, "Invalid inventory query".into()));
    }
    app.monitor
        .inventory(&kind, query.page)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))
}
#[derive(serde::Deserialize)]
struct IncidentWindow {
    from: Option<u64>,
    to: Option<u64>,
}
async fn incident_history(
    State(app): State<App>,
    Query(query): Query<IncidentWindow>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let window = match (query.from, query.to) {
        (None, None) => None,
        (Some(from), Some(to)) if from < to && to - from <= 21600 => Some((from, to)),
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "Invalid incident time window".into(),
            ));
        }
    };
    app.db
        .incident_history(&app.scope, app.demo, window)
        .await
        .map(Json)
        .map_err(db_error)
}
async fn activity(State(app): State<App>) -> Result<Json<Value>, (StatusCode, String)> {
    app.db
        .activity(&app.scope, app.demo)
        .await
        .map(Json)
        .map_err(db_error)
}
async fn settings(State(app): State<App>) -> Result<Json<store::Settings>, (StatusCode, String)> {
    app.db.settings().await.map(Json).map_err(db_error)
}
fn db_error(_: String) -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Dashboard storage operation failed".into(),
    )
}
async fn save_settings(
    State(app): State<App>,
    headers: HeaderMap,
    Json(settings): Json<store::Settings>,
) -> Result<Json<store::Settings>, (StatusCode, String)> {
    if headers
        .get("x-natsui-request")
        .and_then(|v| v.to_str().ok())
        != Some("1")
    {
        return Err((StatusCode::FORBIDDEN, "Missing request header".into()));
    }
    settings
        .validate()
        .map_err(|s| (StatusCode::BAD_REQUEST, s))?;
    app.db
        .save_settings(settings.clone(), &app.scope, app.demo)
        .await
        .map_err(db_error)?;
    *app.settings_cache.write().await = settings.clone();
    Ok(Json(settings))
}

async fn collect(app: App) {
    let mut last_status = String::new();
    let started = std::time::Instant::now();
    let mut previous_nodes = json!({});
    loop {
        let snapshot = if app.demo {
            simulation::snapshot(&app.scope, started.elapsed().as_secs())
        } else {
            let mut connection_issue = None;
            if app.nats.read().await.is_none()
                && let Some(config) = &app.connection
            {
                match config.connect().await {
                    Ok(client) => *app.nats.write().await = Some(client),
                    Err(reason) => connection_issue = Some(reason),
                }
            }
            let client = app.nats.read().await.clone();
            match client {
                Some(client) => match tokio::time::timeout(
                    Duration::from_secs(20),
                    telemetry::observe(&client, &app.prefix, &app.scope),
                )
                .await
                {
                    Ok(s) => s,
                    Err(_) => {
                        Snapshot::unavailable("Collection exceeded its time budget", &app.scope)
                    }
                },
                None => Snapshot::unavailable(
                    connection_issue
                        .as_deref()
                        .unwrap_or("NATS connection unavailable"),
                    &app.scope,
                ),
            }
        };
        if snapshot.status != last_status {
            let _ = app
                .db
                .event(
                    &app.scope,
                    app.demo,
                    "collection",
                    &format!("Collection state: {}", snapshot.status),
                )
                .await;
            last_status = snapshot.status.clone();
        }
        let monitoring = app.monitor.current.read().await.clone();
        let settings = match app.db.settings().await {
            Ok(settings) => {
                *app.settings_cache.write().await = settings.clone();
                settings
            }
            Err(_) => app.settings_cache.read().await.clone(),
        };
        let previous = app.current.read().await.clone();
        let events = incidents::changes(
            &previous,
            &snapshot,
            &previous_nodes,
            &monitoring,
            settings.backlog_threshold,
        );
        if let Err(error) = app.db.incidents(&app.scope, app.demo, events).await {
            eprintln!("Incident write failed: {error}");
        }
        previous_nodes = monitoring;
        if let Err(error) = app
            .db
            .sample_resources(&snapshot, &app.monitor.current.read().await.clone())
            .await
        {
            eprintln!("History write failed: {error}");
        }
        *app.current.write().await = snapshot;
        let settings = app.settings_cache.read().await.clone();
        tokio::time::sleep(Duration::from_secs(settings.refresh_seconds)).await;
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use tower::ServiceExt;
    #[tokio::test]
    async fn local_boundary_rejects_rebinding_and_cross_origin() {
        for (host, origin, expected) in [
            ("127.0.0.1:4321", "http://127.0.0.1:4321", StatusCode::OK),
            ("localhost:4321", "http://localhost:4321", StatusCode::OK),
            (
                "attacker.example",
                "http://attacker.example",
                StatusCode::FORBIDDEN,
            ),
            (
                "127.0.0.1:4321",
                "https://attacker.example",
                StatusCode::FORBIDDEN,
            ),
        ] {
            let app = Router::new()
                .route("/", get(|| async { "ok" }))
                .layer(axum::middleware::from_fn(local_request));
            let request = axum::http::Request::builder()
                .uri("/")
                .header("host", host)
                .header("origin", origin)
                .body(axum::body::Body::empty())
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                assert!(response.headers().contains_key("content-security-policy"));
            }
        }
    }
}
