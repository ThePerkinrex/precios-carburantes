use std::{fs::File, sync::Arc};

use axum::{
    Extension, Router,
    extract::{Path, State},
    http::{HeaderMap, Uri, header},
    middleware,
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use database_access::{DEFAULT_DB_PATH, get_connection_manager};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use reqwest::StatusCode;
use tracing::{debug, info, level_filters::LevelFilter, warn};
use tower_http::{CompressionLevel, compression::CompressionLayer};
use tracing_subscriber::EnvFilter;

use crate::{
    api::route::{load_route, require_route_access},
    auth::ClientAuth,
    certs::CertManager,
    config::Config,
    error::AppError,
    files::load_file_hidden,
};

type DbPool = Pool<SqliteConnectionManager>;

mod api;
mod auth;
mod certs;
mod config;
mod enroll;
mod error;
mod files;
mod notify;

// fn wants_html(headers: &HeaderMap) -> bool {
//     debug!("WANTS HTML. Accept: {:?}", headers.get(header::ACCEPT));
//     headers
//         .get(header::ACCEPT)
//         .and_then(|v| v.to_str().ok())
//         .map(|v| v.contains("text/html"))
//         .unwrap_or(false)
// }

async fn get_route(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Path((hash, route_idx)): Path<(String, usize)>,
) -> Result<Response, AppError> {
    let conn = pool.get()?;
    require_route_access(&conn, &auth.username, &hash)?;
    let data = load_route(&conn, &hash)?.ok_or(AppError::FileNotFound)?;
    let _ = data.routes.get(route_idx).ok_or(AppError::FileNotFound)?;

    // Keeps the search history's order and "last opened" up to date. Opening
    // a shared trip's route doesn't add it to the history.
    conn.execute(
        "UPDATE route_searches SET last_used_at = ?3, last_route_idx = ?4
         WHERE username = ?1 AND hash = ?2",
        rusqlite::params![auth.username, hash, enroll::now(), route_idx as i64],
    )?;
    drop(conn);

    load_file_hidden("route").await
}

/// Opening a trip share link. The page claims it with a POST from JS, so
/// anything that merely fetches the URL (like a link preview) can't use it up.
async fn trip_claim_page(Path(_token): Path<String>) -> Result<Response, AppError> {
    load_file_hidden("trip_claim").await
}

/// Where links to a stop sent from the co-pilot lead: the page lets the driver
/// choose the app to open it in.
async fn stop_page(Path(_station): Path<i64>) -> Result<Response, AppError> {
    load_file_hidden("stop").await
}

/// `service invite <cn> <label> [--admin]`: prints a one-time enrollment
/// link. For bootstrapping the first admin, or when nobody can reach the
/// admin panel. Run from the service's working directory.
fn run_invite_cli(args: &[String], config: &Config, pool: &DbPool) -> Result<(), String> {
    let (cn, label, admin) = match args {
        [cn, label] => (cn, label, false),
        [cn, label, flag] if flag == "--admin" => (cn, label, true),
        _ => return Err("usage: service invite <cn> <label> [--admin]".into()),
    };
    let conn = pool.get().map_err(|e| e.to_string())?;
    let invite =
        enroll::create_invite(&conn, config, cn, label, "cli").map_err(|e| e.to_string())?;
    if admin {
        conn.execute(
            "INSERT OR IGNORE INTO user_roles (username, role) VALUES (?1, ?2)",
            rusqlite::params![cn, auth::ADMIN_USERS_ROLE],
        )
        .map_err(|e| e.to_string())?;
    }
    let expires = time::OffsetDateTime::from_unix_timestamp(invite.expires_at)
        .map(|t| t.to_string())
        .unwrap_or_default();
    println!("{}", invite.url);
    eprintln!("(single use, expires {expires})");
    Ok(())
}

/// The files a browser fetches when installing the app (to the home screen or desktop): the
/// manifest and the app's icons. Browsers fetch the manifest without credentials (so without the
/// client cert), and some fetch the icons that way too, so they're served to anyone, like
/// /enroll. Nothing in them is private. In production they're on the no-cert host (see
/// `Config::no_cert_url`); nginx sends such requests to the app's host there.
const INSTALL_FILES: &[&str] = &[
    "images/icon-192.png",
    "images/icon-512.png",
    "images/icon-maskable-512.png",
    "images/apple-touch-icon.png",
    "images/favicon.svg",
    "images/favicon.ico",
];

fn install_files() -> Router<DbPool> {
    INSTALL_FILES.iter().fold(
        Router::new().route("/files/manifest.webmanifest", get(manifest)),
        |router, file| {
            router.route(
                &format!("/files/{file}"),
                get(move || files::load_file(*file)),
            )
        },
    )
}

/// The manifest, with absolute URLs: the app's pages on `public_url`, its icons on
/// `no_cert_url`. It can be fetched from either host (and redirected from one to the other), so
/// relative URLs would resolve against the wrong one.
async fn manifest(Extension(config): Extension<Arc<Config>>) -> Result<Response, AppError> {
    let file = files::load_file("manifest.webmanifest").await?;
    let bytes = axum::body::to_bytes(file.into_body(), usize::MAX)
        .await
        .map_err(|e| AppError::IO(std::io::Error::other(e)))?;
    let mut manifest: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| AppError::IO(std::io::Error::other(e)))?;
    absolutize_manifest(&mut manifest, config.public_url(), config.no_cert_url());
    Ok((
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            // Fetched in CORS mode, and from another origin when it's redirected to the no-cert
            // host. Nothing in it is private.
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        manifest.to_string(),
    )
        .into_response())
}

fn absolutize_manifest(manifest: &mut serde_json::Value, app_url: &str, icons_url: &str) {
    let absolute = |base: &str, value: &mut serde_json::Value| {
        if let Some(path) = value.as_str().filter(|p| p.starts_with('/')) {
            *value = format!("{base}{path}").into();
        }
    };
    for key in ["id", "start_url", "scope"] {
        if let Some(value) = manifest.get_mut(key) {
            absolute(app_url, value);
        }
    }
    if let Some(icons) = manifest.get_mut("icons").and_then(|i| i.as_array_mut()) {
        for icon in icons {
            if let Some(src) = icon.get_mut("src") {
                absolute(icons_url, src);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::absolutize_manifest;

    #[test]
    fn manifest_urls_point_at_their_hosts() {
        let mut manifest = serde_json::json!({
            "start_url": "/files/index.html",
            "scope": "/",
            "icons": [{ "src": "/files/images/icon-192.png" }, { "src": "https://x/i.png" }],
        });
        absolutize_manifest(&mut manifest, "https://app", "https://open");
        assert_eq!(manifest["start_url"], "https://app/files/index.html");
        assert_eq!(manifest["scope"], "https://app/");
        assert_eq!(manifest["icons"][0]["src"], "https://open/files/images/icon-192.png");
        assert_eq!(manifest["icons"][1]["src"], "https://x/i.png");
    }
}

async fn not_found() -> Result<Response, AppError> {
    load_file_hidden("not_found.html").await.map(|mut r| {
        *r.status_mut() = StatusCode::NOT_FOUND;
        r
    })
}
#[tokio::main]
async fn main() {
    dotenvy::dotenv().unwrap();
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .with_env_var("PRICE_LOG")
        .from_env_lossy();
    // stderr, so stdout carries only a CLI command's output (e.g. the invite URL).
    tracing_subscriber::fmt()
        .with_env_filter(filter.clone())
        .with_writer(std::io::stderr)
        .init();

    info!("EnvFilter: {}", filter);

    info!("Features: {}", env!("BUILD_FEATURES"));

    let config: Config =
        serde_json::from_reader(File::open("service.config.json").unwrap()).unwrap();

    info!("Config: {config:#?}");

    info!("Starting up process service");

    let manager = get_connection_manager(DEFAULT_DB_PATH).unwrap();
    let pool = r2d2::Pool::new(manager).unwrap();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some((cmd, rest)) = args.split_first() {
        let result = match cmd.as_str() {
            "invite" => run_invite_cli(rest, &config, &pool),
            _ => Err(format!("unknown command {cmd:?}; available: invite")),
        };
        if let Err(e) = result {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }

    let addr = config.addr.to_slice().to_vec();
    if config.dev.is_some() && addr.iter().any(|a| !a.ip().is_loopback()) {
        warn!(
            "`dev` is set and the service listens on a non-loopback address: \
             requests without auth headers are treated as the dev user"
        );
    }

    let certs = Arc::new(CertManager::new(config.certs.clone()).await.unwrap());
    certs.clone().spawn_crl_refresh_task();

    let notifier = Arc::new(notify::Notifier::new(&config).await.unwrap());
    notifier.clone().spawn_outbox_task(pool.clone());

    // Everything except enrollment requires a verified client cert.
    let protected = Router::new()
        .nest("/api", api::get_router())
        .nest("/files", files::get_router())
        .route("/", get(|| async { Redirect::to("/files/index.html") }))
        .route("/route/{hash}/{id}", get(get_route))
        .route("/trips/claim/{token}", get(trip_claim_page))
        .route("/stop/{station}", get(stop_page))
        .fallback(not_found)
        .layer(middleware::from_fn(auth::auth_middleware));

    let app = protected
        .nest("/enroll", enroll::get_router())
        .merge(install_files())
        .layer(middleware::from_fn(error::log_app_errors))
        .layer(Extension(certs))
        .layer(Extension(notifier))
        .layer(Extension(Arc::new(config)))
        // The station list is megabytes of JSON. The fastest level still shrinks it about as
        // much, for a fraction of the Pi's CPU.
        .layer(CompressionLayer::new().quality(CompressionLevel::Fastest))
        .with_state(pool);

    // let addr = std::env::var("PRICE_ADDR").unwrap_or_else(|_| "127.0.0.1:8001".into());

    // run our app with hyper, listening globally on port 3000
    let listener = tokio::net::TcpListener::bind(&*addr).await.unwrap();
    info!("Listening on http://{}", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}
