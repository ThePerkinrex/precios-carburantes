mod detours;
mod line;
mod prices;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use bytemuck::{Pod, Zeroable};
use geo_types::LineString;
use polyline::errors::PolylineError;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha3::{Digest, Sha3_256};
use thiserror::Error;
use tokio::{
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::{DbPool, auth::ClientAuth, enroll::now, error::AppError};

#[derive(Debug, Error)]
pub enum RouteError {
    #[error("Polyline: {0}")]
    Polyline(#[from] PolylineError),
    #[error("Net: {0}")]
    Net(#[from] reqwest::Error),
    #[error("Parse: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("OSRM could not find a route: {0}")]
    NoRoute(String),
    #[error("DB: {0}")]
    Db(#[from] rusqlite::Error),
}

#[derive(Debug, Deserialize, Pod, Clone, Copy, PartialEq, Zeroable)]
#[repr(C)]
struct Waypoint(f64, f64);

#[derive(Debug, Deserialize)]
struct RouteRequest {
    waypoints: Vec<Waypoint>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OSMRLeg {
    duration: f64,
    distance: f64,
    annotation: OSMRAnnotation,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OSMRAnnotation {
    distance: Vec<f64>,
    duration: Vec<f64>,
}

#[derive(Debug, Deserialize, Serialize)]
struct OSRMWaypoint {
    hint: String,
    name: String,
    distance: f64,
    location: (f64, f64),
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OSRMRoute {
    geometry: String,
    duration: f64,
    distance: f64,
    legs: Vec<OSMRLeg>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RouteOSRMResponse {
    code: String,
    #[serde(default)]
    pub routes: Vec<OSRMRoute>,
    #[serde(default)]
    waypoints: Vec<OSRMWaypoint>,
    message: Option<String>,
}

#[derive(Debug, Serialize)]
struct Route {
    geometry: LineString<f64>,
    duration: f64,
    distance: f64,
    legs: Vec<OSMRLeg>,
}

impl TryFrom<OSRMRoute> for Route {
    type Error = PolylineError;

    fn try_from(x: OSRMRoute) -> Result<Self, Self::Error> {
        Ok(Self {
            geometry: polyline::decode_polyline(&x.geometry, 5)?,
            duration: x.duration,
            distance: x.distance,
            legs: x.legs,
        })
    }
}

#[derive(Debug, Serialize)]
struct RoutesResponse {
    waypoints: Vec<OSRMWaypoint>,
    routes: Vec<Route>,
}

#[derive(Debug, Serialize)]
struct RouteResponse {
    waypoints: Vec<OSRMWaypoint>,
    route: Route,
}

/// The public OSRM demo server allows at most one request per second. Every
/// call goes through this lock, which holds the time of the last request.
static OSRM_LAST_REQUEST: Mutex<Option<Instant>> = Mutex::const_new(None);
const OSRM_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Holding the lock this long keeps everyone else's searches waiting.
const OSRM_TIMEOUT: Duration = Duration::from_secs(30);

/// Sends a request once the server's rate limit allows it, and returns the
/// answer's body, also for errors (OSRM explains them in it). `last_request`
/// is `OSRM_LAST_REQUEST`, locked.
async fn osrm_get(
    last_request: &mut Option<Instant>,
    client: reqwest::ClientBuilder,
    url: &str,
) -> Result<String, RouteError> {
    let client = client.timeout(OSRM_TIMEOUT).build()?;
    if let Some(last) = *last_request {
        tokio::time::sleep_until(last + OSRM_MIN_INTERVAL).await;
    }
    tracing::info!("URL: {url}");
    let answer = async {
        let resp = client.get(url).send().await?;
        let status = resp.status();
        Ok::<_, reqwest::Error>((status, resp.text().await?)) // raw text, not .json()
    }
    .await;
    *last_request = Some(Instant::now());

    let (status, body) = answer?;
    if !status.is_success() {
        tracing::warn!("OSRM status={status} body={body}");
    }
    Ok(body)
}

async fn query_osrm(
    last_request: &mut Option<Instant>,
    waypoints: &[Waypoint],
) -> Result<RouteOSRMResponse, RouteError> {
    const BASE_URI: &str = "https://router.project-osrm.org/route/v1/driving/";
    let url = format!(
        "{BASE_URI}{}?annotations=distance,duration&overview=full&alternatives=3",
        waypoints
            .iter()
            .map(|Waypoint(lat, lon)| format!("{lon},{lat}"))
            .collect::<Vec<_>>()
            .join(";")
    );

    let client = reqwest::Client::builder()
        .user_agent("precios-carburantes/0.1 (contact: theperkinrex@gmail.com)");
    let body = osrm_get(last_request, client, &url).await?;

    let parsed: RouteOSRMResponse = match serde_json::from_str(&body) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("Failed to parse OSRM response: {e}\nBody was: {body}");
            return Err(RouteError::Parse(e));
        }
    };

    if parsed.code != "Ok" {
        return Err(RouteError::NoRoute(parsed.message.unwrap_or(parsed.code)));
    }

    Ok(parsed)
}

/// OSRM's car profile is steadily slow on long trips: over ten of them across
/// Spain it took 4-11% longer than Google Maps without traffic. This factor
/// brings the average error from 7.3% to 1.6% (see issue #14).
const OSRM_DURATION_FACTOR: f64 = 0.93;

/// What a list of routes shows about one of them.
#[derive(Debug, Serialize)]
pub struct RouteSummary {
    pub distance: f64,
    pub duration: f64,
    /// OSRM's name for the first/last waypoint (a street), if it has one.
    pub from: Option<String>,
    pub to: Option<String>,
}

impl RouteOSRMResponse {
    /// Applies `OSRM_DURATION_FACTOR` to the totals and to every segment (which
    /// give the arrival time at each station).
    fn correct_durations(&mut self) {
        for route in &mut self.routes {
            route.duration *= OSRM_DURATION_FACTOR;
            for leg in &mut route.legs {
                leg.duration *= OSRM_DURATION_FACTOR;
                for duration in &mut leg.annotation.duration {
                    *duration *= OSRM_DURATION_FACTOR;
                }
            }
        }
    }

    /// Every alternative's summary, in order.
    pub fn summaries(&self) -> Vec<RouteSummary> {
        (0..self.routes.len())
            .filter_map(|i| self.summary(i))
            .collect()
    }

    pub fn summary(&self, route_idx: usize) -> Option<RouteSummary> {
        let route = self.routes.get(route_idx)?;
        let name = |wp: Option<&OSRMWaypoint>| wp.map(|w| w.name.clone()).filter(|n| !n.is_empty());
        Some(RouteSummary {
            distance: route.distance,
            duration: route.duration,
            from: name(self.waypoints.first()),
            to: name(self.waypoints.last()),
        })
    }
}

/// Routes are stored as OSRM sent them and their durations corrected here, so
/// the correction also reaches the ones stored before it, and can change.
pub fn load_route(conn: &Connection, hash: &str) -> Result<Option<RouteOSRMResponse>, RouteError> {
    let data: Option<String> = conn
        .query_one(
            "SELECT data FROM routes WHERE hash = ?",
            params![hash],
            |r| r.get(0),
        )
        .optional()?;

    let mut route: Option<RouteOSRMResponse> =
        data.map(|data| serde_json::from_str(&data)).transpose()?;
    if let Some(route) = &mut route {
        route.correct_durations();
    }
    Ok(route)
}

/// Removes a route from the user's search history. They keep access only if
/// it's the route of a trip they own or claimed.
async fn forget_search(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Path(hash): Path<String>,
) -> Result<axum::http::StatusCode, AppError> {
    let conn = pool.get()?;
    let deleted = conn.execute(
        "DELETE FROM route_searches WHERE username = ?1 AND hash = ?2",
        params![auth.username, hash],
    )?;
    if deleted == 0 {
        return Err(AppError::FileNotFound);
    }
    forget_route_if_unused(&conn, &hash)?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

pub async fn get_route_from_db(
    pool: DbPool,
    hash: &str,
) -> Result<Option<RouteOSRMResponse>, RouteError> {
    load_route(&pool.get().unwrap(), hash)
}

async fn find_routes(pool: DbPool, waypoints: &[Waypoint]) -> Result<String, RouteError> {
    let hash = Sha3_256::new()
        .chain_update(bytemuck::cast_slice(waypoints))
        .finalize();
    let hash = hash
        .iter()
        .map(|a| format!("{a:02x}"))
        .reduce(|a, b| a + &b)
        .unwrap_or_default();

    tracing::info!("Hash: {hash}");

    if get_route_from_db(pool.clone(), &hash).await?.is_some() {
        return Ok(hash);
    }

    let mut last_request = OSRM_LAST_REQUEST.lock().await;

    // Another request for the same waypoints may have fetched it while we waited.
    if get_route_from_db(pool.clone(), &hash).await?.is_some() {
        return Ok(hash);
    }

    let data = query_osrm(&mut last_request, waypoints).await;
    drop(last_request);

    let data = serde_json::to_string(&data?)?;
    pool.get().unwrap().execute(
        "INSERT OR IGNORE INTO routes(hash, data) VALUES(?, ?)",
        params![&hash, &data],
    )?;

    Ok(hash)
}

/// Routes are private: a user sees one only if they searched it, own a trip
/// on it, or claimed a share link for such a trip. Everyone else gets a 404,
/// as if it didn't exist.
pub fn can_see_route(conn: &Connection, username: &str, hash: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM route_searches WHERE username = ?1 AND hash = ?2)
            OR EXISTS (
                SELECT 1 FROM trips t
                WHERE t.hash = ?2 AND (
                    t.username = ?1
                    OR EXISTS (SELECT 1 FROM trip_shares s WHERE s.trip_id = t.id AND s.claimed_by = ?1)
                )
            )",
        params![username, hash],
        |r| r.get(0),
    )
}

pub fn require_route_access(conn: &Connection, username: &str, hash: &str) -> Result<(), AppError> {
    if can_see_route(conn, username, hash)? {
        Ok(())
    } else {
        Err(AppError::FileNotFound)
    }
}

/// Deletes a stored route once no search or trip refers to it any more.
pub fn forget_route_if_unused(conn: &Connection, hash: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM routes WHERE hash = ?1
            AND NOT EXISTS (SELECT 1 FROM route_searches WHERE hash = ?1)
            AND NOT EXISTS (SELECT 1 FROM trips WHERE hash = ?1)",
        params![hash],
    )?;
    Ok(())
}

#[derive(Debug, Serialize)]
struct CreateRouteResponse {
    hash: String,
}

async fn create_route(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Json(req): Json<RouteRequest>,
) -> Result<Json<CreateRouteResponse>, AppError> {
    // Searching a route is what gives access to it, and puts it in the
    // user's search history. The stored route can be deleted between finding
    // it and recording the search (when its last user forgets it): then the
    // insert fails its foreign key, and one more try fetches it again.
    for attempt in 0.. {
        let hash = find_routes(pool.clone(), &req.waypoints).await?;
        let recorded = pool.get()?.execute(
            "INSERT INTO route_searches (username, hash, searched_at, last_used_at)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT (username, hash) DO UPDATE SET searched_at = excluded.searched_at",
            params![auth.username, hash, now()],
        );
        match recorded {
            Ok(_) => return Ok(Json(CreateRouteResponse { hash })),
            Err(e)
                if attempt == 0
                    && e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) => {}
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!()
}

async fn get_routes(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Path(hash): Path<String>,
) -> Result<Json<RoutesResponse>, AppError> {
    let conn = pool.get()?;
    require_route_access(&conn, &auth.username, &hash)?;
    let data = load_route(&conn, &hash)?.ok_or(AppError::FileNotFound)?;

    Ok(Json(RoutesResponse {
        waypoints: data.waypoints,
        routes: data
            .routes
            .into_iter()
            .map(TryFrom::try_from)
            .collect::<Result<Vec<_>, PolylineError>>()
            .map_err(RouteError::Polyline)?,
    }))
}

/// One of a route's alternatives, if `username` may see it.
fn route_for(
    conn: &Connection,
    username: &str,
    hash: &str,
    route_idx: usize,
) -> Result<RouteResponse, AppError> {
    require_route_access(conn, username, hash)?;
    let data = load_route(conn, hash)?.ok_or(AppError::FileNotFound)?;

    let route = data.routes.get(route_idx).ok_or(AppError::FileNotFound)?;
    let route = Route::try_from(route.clone()).map_err(RouteError::Polyline)?;

    Ok(RouteResponse {
        waypoints: data.waypoints,
        route,
    })
}

async fn get_route(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Path((hash, route_idx)): Path<(String, usize)>,
) -> Result<Json<RouteResponse>, AppError> {
    route_for(&*pool.get()?, &auth.username, &hash, route_idx).map(Json)
}

pub fn get_router() -> Router<DbPool> {
    Router::new()
        .route("/", post(create_route))
        .route("/{hash}", get(get_routes).delete(forget_search))
        .route("/{hash}/{route_idx}", get(get_route))
        .nest("/{hash}/{route_idx}/prices", prices::get_router())
        .nest("/{hash}/{route_idx}/detours", detours::get_router())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_route_corrects_every_duration_but_no_distance() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE routes (hash TEXT PRIMARY KEY, data TEXT NOT NULL)")
            .unwrap();
        let data = r#"{
            "code": "Ok",
            "routes": [{
                "geometry": "",
                "duration": 300.0,
                "distance": 5000.0,
                "legs": [{
                    "duration": 300.0,
                    "distance": 5000.0,
                    "annotation": { "distance": [2000.0, 3000.0], "duration": [100.0, 200.0] }
                }]
            }],
            "waypoints": []
        }"#;
        conn.execute("INSERT INTO routes VALUES ('h', ?1)", params![data])
            .unwrap();

        // Twice: loading doesn't change what is stored.
        for _ in 0..2 {
            let loaded = load_route(&conn, "h").unwrap().unwrap();
            let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "{a} != {b}");

            let summary = loaded.summary(0).unwrap();
            close(summary.duration, 300.0 * OSRM_DURATION_FACTOR);
            close(summary.distance, 5000.0);

            let leg = &loaded.routes[0].legs[0];
            close(leg.duration, 300.0 * OSRM_DURATION_FACTOR);
            close(leg.annotation.duration[0], 100.0 * OSRM_DURATION_FACTOR);
            close(leg.annotation.duration[1], 200.0 * OSRM_DURATION_FACTOR);
            assert_eq!(leg.annotation.distance, [2000.0, 3000.0]);
        }
        assert!(load_route(&conn, "missing").unwrap().is_none());
    }
}
