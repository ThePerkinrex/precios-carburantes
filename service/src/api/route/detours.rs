//! How much longer the trip gets by stopping at a station, by road.

use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use geo::Point;
use geo_types::Coord;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{
    OSRM_DURATION_FACTOR, OSRM_LAST_REQUEST, RouteError,
    line::{RouteLine, RoutePoint},
    osrm_get, route_for,
};
use crate::{DbPool, auth::ClientAuth, error::AppError};

/// A detour leaves the route up to this far before the station and is back
/// on it this far after. Closer, it can miss the exits it needs; much further,
/// OSRM may prefer another road to the route's (seen at 20 km, not at 10).
const WINDOW_M: f64 = 10_000.0;

/// The public server takes 100 coordinates per table, and each station needs
/// three: itself, and where the route is left and rejoined.
const MAX_STATIONS: usize = 33;

#[derive(Deserialize)]
struct DetoursRequest {
    stations: Vec<i64>,
}

/// Extra meters and seconds compared to staying on the route.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
struct Detour {
    station: i64,
    distance: f64,
    duration: f64,
}

struct Candidate {
    station: i64,
    coord: Coord<f64>,
    before: RoutePoint,
    after: RoutePoint,
}

#[derive(Deserialize)]
struct TableResponse {
    code: String,
    message: Option<String>,
    /// `[source][destination]`; null where there's no way.
    #[serde(default)]
    distances: Vec<Vec<Option<f64>>>,
    #[serde(default)]
    durations: Vec<Vec<Option<f64>>>,
}

fn table_url(candidates: &[Candidate]) -> String {
    let coords = candidates
        .iter()
        .flat_map(|c| [c.coord, c.before.coord, c.after.coord])
        .map(|c| format!("{:.6},{:.6}", c.x, c.y))
        .collect::<Vec<_>>()
        .join(";");
    format!(
        "https://router.project-osrm.org/table/v1/driving/{coords}?annotations=duration,distance"
    )
}

/// The detours in a response to `table_url(candidates)`, with their durations
/// as OSRM gives them (uncorrected). Stations it can't reach are left out.
fn detours_from_table(candidates: &[Candidate], table: &TableResponse) -> Vec<Detour> {
    let via = |cells: &[Vec<Option<f64>>], i: usize| {
        let cell = |from: usize, to: usize| *cells.get(from)?.get(to)?;
        Some(cell(3 * i + 1, 3 * i)? + cell(3 * i, 3 * i + 2)?)
    };
    candidates
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let on_route = c.after.distance_along - c.before.distance_along;
            // The route's durations are already corrected.
            let on_route_time = (c.after.duration - c.before.duration) / OSRM_DURATION_FACTOR;
            Some(Detour {
                station: c.station,
                distance: (via(&table.distances, i)? - on_route).max(0.0),
                duration: (via(&table.durations, i)? - on_route_time).max(0.0),
            })
        })
        .collect()
}

fn load_detours(
    conn: &Connection,
    hash: &str,
    route_idx: usize,
    stations: &[i64],
) -> rusqlite::Result<HashMap<i64, Detour>> {
    let mut stmt = conn.prepare(
        "SELECT distance, duration FROM route_detours
         WHERE hash = ?1 AND route_idx = ?2 AND station_id = ?3",
    )?;
    let mut found = HashMap::new();
    for &station in stations {
        let detour = stmt
            .query_row(params![hash, route_idx as i64, station], |r| {
                Ok(Detour {
                    station,
                    distance: r.get(0)?,
                    duration: r.get(1)?,
                })
            })
            .optional()?;
        if let Some(detour) = detour {
            found.insert(station, detour);
        }
    }
    Ok(found)
}

fn store_detours(
    conn: &mut Connection,
    hash: &str,
    route_idx: usize,
    detours: &[Detour],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    for d in detours {
        tx.execute(
            "INSERT OR REPLACE INTO route_detours (hash, route_idx, station_id, distance, duration)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![hash, route_idx as i64, d.station, d.distance, d.duration],
        )?;
    }
    tx.commit()
}

fn find_candidates(
    conn: &Connection,
    line: &RouteLine,
    stations: &[i64],
) -> rusqlite::Result<Vec<Candidate>> {
    let mut stmt = conn.prepare(
        "SELECT longitud, latitud FROM estaciones
         WHERE id = ?1 AND longitud IS NOT NULL AND latitud IS NOT NULL",
    )?;
    let mut candidates = Vec::with_capacity(stations.len());
    for &station in stations {
        let coord = stmt
            .query_row([station], |r| {
                Ok(Coord {
                    x: r.get(0)?,
                    y: r.get(1)?,
                })
            })
            .optional()?;
        let Some(coord) = coord else { continue };
        let Some(pos) = line.locate(Point::from(coord)) else {
            continue;
        };
        let (before, after) = line.around(pos.distance_along, WINDOW_M);
        candidates.push(Candidate {
            station,
            coord,
            before,
            after,
        });
    }
    Ok(candidates)
}

/// The detours to up to `MAX_STATIONS` stations. The ones that can't be worked
/// out (unknown or unreachable stations) are missing from the answer.
async fn get_detours(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Path((hash, route_idx)): Path<(String, usize)>,
    Json(mut req): Json<DetoursRequest>,
) -> Result<Json<Vec<Detour>>, AppError> {
    req.stations.sort_unstable();
    req.stations.dedup();
    if req.stations.len() > MAX_STATIONS {
        return Err(AppError::BadRequest(
            format!("At most {MAX_STATIONS} stations").into(),
        ));
    }

    let route = route_for(&*pool.get()?, &auth.username, &hash, route_idx)?.route;
    let mut found = load_detours(&*pool.get()?, &hash, route_idx, &req.stations)?;

    if found.len() < req.stations.len()
        && let Some(line) = RouteLine::new(&route)
    {
        let mut last_request = OSRM_LAST_REQUEST.lock().await;
        // Another request may have fetched some while we waited.
        found = load_detours(&*pool.get()?, &hash, route_idx, &req.stations)?;
        req.stations.retain(|id| !found.contains_key(id));
        let candidates = find_candidates(&*pool.get()?, &line, &req.stations)?;

        if !candidates.is_empty() {
            let client = reqwest::Client::builder().user_agent("precios-carburantes/0.1");
            let body = osrm_get(&mut last_request, client, &table_url(&candidates)).await?;
            drop(last_request);

            let table: TableResponse = serde_json::from_str(&body).map_err(RouteError::Parse)?;
            if table.code != "Ok" {
                return Err(RouteError::NoRoute(table.message.unwrap_or(table.code)).into());
            }
            let fetched = detours_from_table(&candidates, &table);
            // Fails if the route was forgotten meanwhile: they're still good.
            if let Err(e) = store_detours(&mut *pool.get()?, &hash, route_idx, &fetched) {
                tracing::warn!("Couldn't store detours: {e}");
            }
            found.extend(fetched.into_iter().map(|d| (d.station, d)));
        }
    }

    // Stored as OSRM sent them and corrected here, as routes are.
    Ok(Json(
        found
            .into_values()
            .map(|d| Detour {
                duration: d.duration * OSRM_DURATION_FACTOR,
                ..d
            })
            .collect(),
    ))
}

pub fn get_router() -> Router<DbPool> {
    Router::new().route("/", post(get_detours))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(station: i64) -> Candidate {
        let point = |distance_along: f64, duration: f64| RoutePoint {
            coord: Coord { x: 0.0, y: 0.0 },
            distance_along,
            duration: duration * OSRM_DURATION_FACTOR,
        };
        Candidate {
            station,
            coord: Coord { x: 0.0, y: 0.0 },
            before: point(5000.0, 200.0),
            after: point(25_000.0, 900.0),
        }
    }

    /// A table with only the cells each station needs: there and back.
    fn table(cells_of: &[(Option<f64>, Option<f64>)]) -> Vec<Vec<Option<f64>>> {
        let n = 3 * cells_of.len();
        let mut cells = vec![vec![None; n]; n];
        for (i, &(there, back)) in cells_of.iter().enumerate() {
            cells[3 * i + 1][3 * i] = there;
            cells[3 * i][3 * i + 2] = back;
        }
        cells
    }

    #[test]
    fn detours_are_the_extra_over_the_route() {
        let candidates = [candidate(1), candidate(2), candidate(3)];
        let response = TableResponse {
            code: "Ok".into(),
            message: None,
            distances: table(&[
                (Some(14_000.0), Some(10_000.0)),
                (Some(9_000.0), Some(10_000.0)), // shorter than the route
                (Some(9_000.0), None),           // no way back
            ]),
            durations: table(&[
                (Some(500.0), Some(400.0)),
                (Some(400.0), Some(400.0)),
                (Some(400.0), None),
            ]),
        };
        let detours = detours_from_table(&candidates, &response);
        assert_eq!(detours.len(), 2);
        assert_eq!((detours[0].station, detours[0].distance), (1, 4000.0));
        assert!((detours[0].duration - 200.0).abs() < 1e-9);
        assert_eq!((detours[1].station, detours[1].distance), (2, 0.0));
        assert!((detours[1].duration - 100.0).abs() < 1e-9);
    }

    #[test]
    fn a_full_request_fits_in_one_table() {
        let candidates: Vec<_> = (0..MAX_STATIONS as i64).map(candidate).collect();
        assert!(table_url(&candidates).matches(';').count() < 100);
    }

    #[test]
    fn stored_detours_go_with_their_route() {
        let dir = tempfile::tempdir().unwrap();
        let manager = database_access::get_connection_manager(dir.path().join("t.db")).unwrap();
        let mut conn = r2d2::ManageConnection::connect(&manager).unwrap();
        conn.execute("INSERT INTO routes (hash, data) VALUES ('h', '{}')", [])
            .unwrap();
        let detour = Detour {
            station: 7,
            distance: 100.0,
            duration: 60.0,
        };
        store_detours(&mut conn, "h", 0, &[detour]).unwrap();
        assert_eq!(load_detours(&conn, "h", 0, &[7, 8]).unwrap()[&7], detour);
        assert!(load_detours(&conn, "h", 1, &[7]).unwrap().is_empty());

        super::super::forget_route_if_unused(&conn, "h").unwrap();
        assert!(load_detours(&conn, "h", 0, &[7]).unwrap().is_empty());
        assert!(store_detours(&mut conn, "h", 0, &[detour]).is_err());
    }
}
