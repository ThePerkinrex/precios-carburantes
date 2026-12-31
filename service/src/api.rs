use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{DbPool, error::AppError};

mod admin;
mod geo;
mod my_stations;
mod notifications;
pub mod route;
mod trips;
mod user;

/// `precios.fecha` is stored as unix seconds; the API exposes it as local time text.
fn format_fecha(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

#[derive(Serialize)]
struct EstacionPrecio {
    id: i64,
    rotulo: Option<String>,
    horario: Option<String>,
    direccion: Option<String>,
    margen: Option<String>,
    municipio: Option<String>,
    localidad: Option<String>,
    provincia: Option<String>,
    cp: Option<String>,
    latitud: f64,
    longitud: f64,
    fecha: String,
    /// When the station's prices last changed (or it came back to the feed).
    ultimo_cambio: String,
    gasoleo_a: Option<f64>,
    gasolina_95: Option<f64>,
}

async fn get_latest_station_data(pool: DbPool) -> Result<Vec<EstacionPrecio>, AppError> {
    let conn = pool.get().unwrap();

    let mut stmt = conn.prepare(
        r#"
            SELECT 
                e.id,
                e.rotulo,
                e.direccion,
                e.municipio,
                e.provincia,
                e.latitud,
                e.longitud,
                (SELECT MAX(fecha) FROM snapshots),
                p.gasoleo_a,
                p.gasolina_95,
                e.margen,
                e.localidad,
                e.horario,
                e.cp,
                p.ultimo_cambio
            FROM estaciones e
            JOIN precios_actuales p ON p.id_estacion = e.id
            "#,
    )?;

    let rows = stmt.query_map([], |row| {
        Ok(EstacionPrecio {
            id: row.get(0)?,
            rotulo: row.get(1)?,
            direccion: row.get(2)?,
            municipio: row.get(3)?,
            provincia: row.get(4)?,
            latitud: row.get(5)?,
            longitud: row.get(6)?,
            fecha: format_fecha(row.get(7)?),
            gasoleo_a: row.get(8)?,
            gasolina_95: row.get(9)?,
            margen: row.get(10)?,
            localidad: row.get(11)?,
            horario: row.get(12)?,
            cp: row.get(13)?,
            ultimo_cambio: row.get::<_, Option<i64>>(14)?.map(format_fecha).unwrap_or_default(),
        })
    })?;

    let mut estaciones = Vec::new();
    for row in rows {
        estaciones.push(row?);
    }

    Ok(estaciones)
}

/// What the page of a stop sent to the driver shows.
#[derive(Serialize)]
struct StationPlace {
    id: i64,
    rotulo: Option<String>,
    direccion: Option<String>,
    municipio: Option<String>,
    latitud: f64,
    longitud: f64,
}

async fn station_place(
    State(pool): State<DbPool>,
    Path(id): Path<i64>,
) -> Result<Json<StationPlace>, AppError> {
    pool.get()?
        .query_row(
            "SELECT id, rotulo, direccion, municipio, latitud, longitud FROM estaciones
             WHERE id = ?1 AND latitud IS NOT NULL AND longitud IS NOT NULL",
            [id],
            |r| {
                Ok(StationPlace {
                    id: r.get(0)?,
                    rotulo: r.get(1)?,
                    direccion: r.get(2)?,
                    municipio: r.get(3)?,
                    latitud: r.get(4)?,
                    longitud: r.get(5)?,
                })
            },
        )
        .optional()?
        .map(Json)
        .ok_or(AppError::FileNotFound)
}

async fn latest_prices(State(pool): State<DbPool>) -> Result<Json<Vec<EstacionPrecio>>, AppError> {
    get_latest_station_data(pool).await.map(Json)
}

#[derive(Serialize)]
struct PricePoint {
    fecha: String,
    gasoleo_a: Option<f64>,
    gasolina_95: Option<f64>,
    taxed: TaxedAverages,
}

/// The averages over only the stations under Spain's general IVA and hydrocarbon tax (all but
/// Canarias, Ceuta and Melilla), and the share of the area's stations they are, so the frontend
/// can undo temporary tax cuts.
#[derive(Serialize)]
struct TaxedAverages {
    gasoleo_a: Option<f64>,
    gasolina_95: Option<f64>,
    share_gasoleo_a: Option<f64>,
    share_gasolina_95: Option<f64>,
}

#[derive(Serialize)]
struct PriceChange {
    fecha: String,
    reportado: bool,
    gasoleo_a: Option<f64>,
    gasolina_95: Option<f64>,
}

/// A station's prices are stored only when they change: the frontend rebuilds the value at
/// every snapshot from the last change at or before it.
#[derive(Serialize)]
struct StationHistory {
    /// Every download since `from`.
    snapshots: Vec<String>,
    /// The station's changes since `from`, plus the last one before it.
    changes: Vec<PriceChange>,
}

#[derive(Deserialize)]
struct StationHistoryParams {
    from: chrono::DateTime<chrono::Utc>,
}

async fn price_history_station(
    Path(id): Path<i64>,
    Query(params): Query<StationHistoryParams>,
    State(state): State<DbPool>,
) -> Result<Json<StationHistory>, AppError> {
    let conn = state.get().unwrap();
    let from = params.from.timestamp();

    let snapshots = conn
        .prepare("SELECT fecha FROM snapshots WHERE fecha >= ? ORDER BY fecha ASC")?
        .query_map(params![from], |row| Ok(format_fecha(row.get(0)?)))?
        .collect::<Result<_, _>>()?;

    let changes = conn
        .prepare(
            r#"
            SELECT fecha, reportado, gasoleo_a, gasolina_95
            FROM precios
            WHERE id_estacion = ?1
              AND fecha >= COALESCE((SELECT MAX(fecha) FROM precios WHERE id_estacion = ?1 AND fecha <= ?2), ?2)
            ORDER BY fecha ASC
            "#,
        )?
        .query_map(params![id, from], |row| {
            Ok(PriceChange {
                fecha: format_fecha(row.get(0)?),
                reportado: row.get(1)?,
                gasoleo_a: row.get(2)?,
                gasolina_95: row.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()?;

    Ok(Json(StationHistory { snapshots, changes }))
}

#[derive(Deserialize)]
struct HistoryParams {
    ccaa_id: Option<String>,
    provincia_id: Option<String>,
    /// Only the snapshots at or after this instant.
    from: Option<chrono::DateTime<chrono::Utc>>,
    /// Only the last snapshot of each day or week (local time), for long windows.
    step: Option<HistoryStep>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum HistoryStep {
    Day,
    Week,
}

impl HistoryStep {
    /// The strftime format that names the step a snapshot falls in.
    fn format(self) -> &'static str {
        match self {
            HistoryStep::Day => "%Y-%m-%d",
            HistoryStep::Week => "%Y-%W",
        }
    }
}

async fn price_history(
    Query(params): Query<HistoryParams>,
    State(state): State<DbPool>,
) -> Result<Json<Vec<PricePoint>>, AppError> {
    let conn = state.get().unwrap();
    let from = params.from.map(|f| f.timestamp());
    let step = params.step.map(HistoryStep::format);

    let precios = conn
        .prepare(
            r#"
            WITH picked AS (
                SELECT MAX(fecha) AS fecha FROM snapshots
                WHERE ?3 IS NULL OR fecha >= ?3
                GROUP BY CASE WHEN ?4 IS NULL THEN fecha ELSE strftime(?4, fecha, 'unixepoch', 'localtime') END
            )
            SELECT
                pp.fecha,
                SUM(suma_gasoleo_a) / SUM(n_gasoleo_a) AS avg_gasoleo,
                SUM(suma_gasolina_95) / SUM(n_gasolina_95) AS avg_gasolina,
                -- Canarias (05), Ceuta (18) and Melilla (19) have their own fuel taxes.
                SUM(suma_gasoleo_a) FILTER (WHERE id_ccaa NOT IN ('05', '18', '19'))
                    / SUM(n_gasoleo_a) FILTER (WHERE id_ccaa NOT IN ('05', '18', '19')),
                SUM(suma_gasolina_95) FILTER (WHERE id_ccaa NOT IN ('05', '18', '19'))
                    / SUM(n_gasolina_95) FILTER (WHERE id_ccaa NOT IN ('05', '18', '19')),
                1.0 * SUM(n_gasoleo_a) FILTER (WHERE id_ccaa NOT IN ('05', '18', '19')) / SUM(n_gasoleo_a),
                1.0 * SUM(n_gasolina_95) FILTER (WHERE id_ccaa NOT IN ('05', '18', '19')) / SUM(n_gasolina_95)
            -- CROSS JOIN keeps picked outer: a primary key lookup per snapshot.
            FROM picked
            CROSS JOIN precios_provincia pp ON pp.fecha = picked.fecha
            WHERE (?1 IS NULL OR id_ccaa = ?1)
              AND (?2 IS NULL OR id_provincia = ?2)
            GROUP BY pp.fecha
            ORDER BY pp.fecha ASC
            "#,
        )?
        .query_map(params![params.ccaa_id, params.provincia_id, from, step], |row| {
            Ok(PricePoint {
                fecha: format_fecha(row.get(0)?),
                gasoleo_a: row.get(1)?,
                gasolina_95: row.get(2)?,
                taxed: TaxedAverages {
                    gasoleo_a: row.get(3)?,
                    gasolina_95: row.get(4)?,
                    share_gasoleo_a: row.get(5)?,
                    share_gasolina_95: row.get(6)?,
                },
            })
        })?
        .collect::<Result<_, _>>()?;

    Ok(Json(precios))
}

#[derive(Serialize)]
struct ProvinciaPrecio {
    id_provincia: String,
    id_ccaa: String,
    gasoleo_a: Option<f64>,
    gasolina_95: Option<f64>,
    /// How many stations the averages cover.
    estaciones: i64,
}

#[derive(Deserialize)]
struct ProvinciasParams {
    ccaa_id: Option<String>,
}

/// Every province's average prices at the latest snapshot, optionally within one region.
async fn province_prices(
    Query(params): Query<ProvinciasParams>,
    State(state): State<DbPool>,
) -> Result<Json<Vec<ProvinciaPrecio>>, AppError> {
    let conn = state.get().unwrap();

    let provincias = conn
        .prepare(
            r#"
            SELECT id_provincia, id_ccaa,
                suma_gasoleo_a / n_gasoleo_a, suma_gasolina_95 / n_gasolina_95,
                MAX(n_gasoleo_a, n_gasolina_95)
            FROM precios_provincia
            WHERE fecha = (SELECT MAX(fecha) FROM snapshots)
              AND (?1 IS NULL OR id_ccaa = ?1)
            "#,
        )?
        .query_map(params![params.ccaa_id], |row| {
            Ok(ProvinciaPrecio {
                id_provincia: row.get(0)?,
                id_ccaa: row.get(1)?,
                gasoleo_a: row.get(2)?,
                gasolina_95: row.get(3)?,
                estaciones: row.get(4)?,
            })
        })?
        .collect::<Result<_, _>>()?;

    Ok(Json(provincias))
}

/// The national forecast of a fuel from the end of day `origen` to `horizonte` days later
/// (see downloader/src/forecast): Spain's average without Canarias, Ceuta and Melilla.
#[derive(Serialize)]
struct NationalForecast {
    combustible: String,
    horizonte: i64,
    origen: String,
    precio: f64,
    cambio: f64,
    bajo: f64,
    alto: f64,
    /// What each input adds to `cambio`, and the facts behind it (national::Explanation in
    /// downloader/src/forecast); null for forecasts made before it was stored.
    explicacion: Option<serde_json::Value>,
}

/// Each fuel's latest national forecasts; empty until `downloader forecast` has run.
async fn price_forecast(
    State(pool): State<DbPool>,
) -> Result<Json<Vec<NationalForecast>>, AppError> {
    let conn = pool.get().unwrap();
    let rows = conn
        .prepare(
            "SELECT combustible, horizonte, origen, precio, cambio, bajo, alto, explicacion FROM pronosticos p
            WHERE origen = (SELECT MAX(origen) FROM pronosticos q WHERE q.combustible = p.combustible)
            ORDER BY combustible, horizonte",
        )?
        .query_map([], |row| {
            Ok(NationalForecast {
                combustible: row.get(0)?,
                horizonte: row.get(1)?,
                origen: row.get(2)?,
                precio: row.get(3)?,
                cambio: row.get(4)?,
                bajo: row.get(5)?,
                alto: row.get(6)?,
                explicacion: row
                    .get::<_, Option<String>>(7)?
                    .and_then(|j| serde_json::from_str(&j).ok()),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(Json(rows))
}

/// U.S. gallons per litre and barrels: futures are quoted in dollars per gallon (products)
/// or per barrel (crude).
const GALLON_L: f64 = 3.785411784;
const BARREL_L: f64 = 158.987294928;

#[derive(Deserialize)]
struct WholesaleParams {
    /// The first day, YYYY-MM-DD; everything if missing.
    desde: Option<String>,
}

/// One day of the market prices pump prices follow, in €/L without taxes. Futures are each
/// trading day's close (`downloader markets`); the pre-tax pump prices are Spain's average
/// without Canarias, Ceuta and Melilla (`downloader forecast`). Missing values are null.
#[derive(Serialize, Default)]
struct WholesaleDay {
    fecha: String,
    /// NY RBOB gasoline and NY Harbor ULSD futures, Brent crude futures.
    gasolina: Option<f64>,
    gasoleo: Option<f64>,
    brent: Option<f64>,
    /// The average pump price without taxes.
    neto_gasolina_95: Option<f64>,
    neto_gasoleo_a: Option<f64>,
}

async fn wholesale_prices(
    Query(params): Query<WholesaleParams>,
    State(pool): State<DbPool>,
) -> Result<Json<Vec<WholesaleDay>>, AppError> {
    let conn = pool.get().unwrap();
    let desde = params.desde.unwrap_or_default();
    let mut days: std::collections::BTreeMap<String, WholesaleDay> = Default::default();
    // Dollars per euro on each trading day of the futures, or the last day before it.
    let mut stmt = conn.prepare(
        "SELECT m.serie, m.fecha, m.valor / (
            SELECT u.valor FROM mercados u WHERE u.serie = 'ecb:USD' AND u.fecha <= m.fecha
            ORDER BY u.fecha DESC LIMIT 1
        ) FROM mercados m
        WHERE m.serie IN ('yf:RB=F', 'yf:HO=F', 'yf:BZ=F') AND m.fecha >= ?1",
    )?;
    let rows = stmt.query_map([&desde], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<f64>>(2)?,
        ))
    })?;
    for row in rows {
        let (serie, fecha, eur) = row?;
        let day = days.entry(fecha.clone()).or_insert_with(|| WholesaleDay {
            fecha,
            ..Default::default()
        });
        match serie.as_str() {
            "yf:RB=F" => day.gasolina = eur.map(|v| v / GALLON_L),
            "yf:HO=F" => day.gasoleo = eur.map(|v| v / GALLON_L),
            _ => day.brent = eur.map(|v| v / BARREL_L),
        }
    }
    let mut stmt =
        conn.prepare("SELECT combustible, fecha, neto FROM precios_netos WHERE fecha >= ?1")?;
    let rows = stmt.query_map([&desde], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
        ))
    })?;
    for row in rows {
        let (fuel, fecha, neto) = row?;
        let day = days.entry(fecha.clone()).or_insert_with(|| WholesaleDay {
            fecha,
            ..Default::default()
        });
        if fuel == "gasoleo_a" {
            day.neto_gasoleo_a = Some(neto);
        } else {
            day.neto_gasolina_95 = Some(neto);
        }
    }
    Ok(Json(days.into_values().collect()))
}

/// A station's odds that its price of a fuel is lower, the same or higher `horizonte` days
/// after the end of day `origen`.
#[derive(Serialize)]
struct StationForecast {
    combustible: String,
    horizonte: i64,
    origen: String,
    baja: f64,
    igual: f64,
    sube: f64,
}

async fn station_forecast(
    Path(id): Path<i64>,
    State(pool): State<DbPool>,
) -> Result<Json<Vec<StationForecast>>, AppError> {
    let conn = pool.get().unwrap();
    let rows = conn
        .prepare(
            "SELECT combustible, horizonte, origen, baja, igual, sube FROM pronosticos_estaciones
            WHERE id_estacion = ? ORDER BY combustible, horizonte",
        )?
        .query_map([id], |row| {
            Ok(StationForecast {
                combustible: row.get(0)?,
                horizonte: row.get(1)?,
                origen: row.get(2)?,
                baja: row.get(3)?,
                igual: row.get(4)?,
                sube: row.get(5)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(Json(rows))
}

pub fn get_router() -> Router<DbPool> {
    Router::new()
        .route("/prices", get(latest_prices))
        .route("/prices/history", get(price_history))
        .route("/prices/provinces", get(province_prices))
        .route("/prices/forecast", get(price_forecast))
        .route("/prices/wholesale", get(wholesale_prices))
        .route("/{id}/place", get(station_place))
        .route("/{id}/history", get(price_history_station))
        .route("/{id}/forecast", get(station_forecast))
        .nest("/user", user::get_router())
        .nest("/admin", admin::get_router())
        .nest("/geo", geo::get_router())
        .nest("/route/", route::get_router())
        .nest("/trips", trips::get_router())
        .nest("/my-stations", my_stations::get_router())
        .nest("/notifications", notifications::get_router())
}
