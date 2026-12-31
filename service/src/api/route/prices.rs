use std::time::Instant;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use geo::Point;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::{
    DbPool,
    api::{
        EstacionPrecio, get_latest_station_data,
        route::{line::RouteLine, route_for},
    },
    auth::ClientAuth,
    error::AppError,
};

#[derive(Serialize)]
struct PositionedStation {
    #[serde(flatten)]
    station: EstacionPrecio,
    distance_along_route: f64,
    duration: f64,
    distance_from_route: f64,
}

#[derive(Deserialize, Default)]
enum RoutePricesQueryOrderBy {
    DistanceToRoute,
    DistanceAlongRoute,
    #[default]
    None,
}

#[derive(Deserialize)]
struct RoutePricesQuery {
    max_distance: Option<f64>,
    #[serde(default)]
    order_by: RoutePricesQueryOrderBy,
}

async fn get_prices_on_route(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Path((hash, route_idx)): Path<(String, usize)>,
    Query(query): Query<RoutePricesQuery>,
) -> Result<Json<Vec<PositionedStation>>, AppError> {
    let start = Instant::now();
    let route = route_for(&*pool.get()?, &auth.username, &hash, route_idx)?;
    let stations = get_latest_station_data(pool).await?;

    debug!("Get data: {:.4}s", start.elapsed().as_secs_f64());
    let start = Instant::now();

    let Some(line) = RouteLine::new(&route.route) else {
        return Ok(Json(Vec::new()));
    };

    debug!("Index route: {:.4}s", start.elapsed().as_secs_f64());
    let start = Instant::now();

    let padding_deg = query.max_distance.unwrap_or(50_000.0) / 111_000.0; // rough m -> deg
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for c in line.points() {
        min_x = min_x.min(c.x);
        max_x = max_x.max(c.x);
        min_y = min_y.min(c.y);
        max_y = max_y.max(c.y);
    }
    let stations: Vec<_> = stations
        .into_iter()
        .filter(|s| {
            s.longitud >= min_x - padding_deg
                && s.longitud <= max_x + padding_deg
                && s.latitud >= min_y - padding_deg
                && s.latitud <= max_y + padding_deg
        })
        .collect();

    debug!(
        "Bbox prefilter: {:.4}s, {} stations remain",
        start.elapsed().as_secs_f64(),
        stations.len()
    );
    let start = Instant::now();

    let mut res: Vec<PositionedStation> = stations
        .into_par_iter()
        .filter_map(|station| {
            let pos = line.locate(Point::new(station.longitud, station.latitud))?;

            if let Some(max_d) = query.max_distance
                && pos.distance_from_route > max_d
            {
                return None;
            }

            Some(PositionedStation {
                distance_along_route: pos.distance_along,
                duration: pos.duration,
                distance_from_route: pos.distance_from_route,
                station,
            })
        })
        .collect();

    debug!(
        "Filter-map (rtree query): {:.4}s",
        start.elapsed().as_secs_f64()
    );
    let start = Instant::now();

    match query.order_by {
        RoutePricesQueryOrderBy::DistanceToRoute => res.sort_by(|a, b| {
            a.distance_from_route
                .partial_cmp(&b.distance_from_route)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        RoutePricesQueryOrderBy::DistanceAlongRoute => res.sort_by(|a, b| {
            a.distance_along_route
                .partial_cmp(&b.distance_along_route)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        RoutePricesQueryOrderBy::None => {}
    }

    debug!("Order: {:.4}s", start.elapsed().as_secs_f64());

    Ok(Json(res))
}

pub fn get_router() -> Router<DbPool> {
    Router::new().route("/", get(get_prices_on_route))
}
