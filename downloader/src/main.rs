use chrono::Local;
use rusqlite::{Result, params};
use serde::{Deserialize, Deserializer};
use std::{collections::HashMap, error::Error, time::Instant};

use database_access::{DEFAULT_DB_PATH, get_connection_manager};
use r2d2_sqlite::SqliteConnectionManager;

mod alerts;
mod backfill;
mod forecast;
mod markets;

// --- Modelos de Datos ---

// Shared by the live and historical endpoints, which return the same format.
#[derive(Debug, Deserialize)]
struct ApiResponse {
    #[serde(rename = "Fecha")]
    fecha: String,
    #[serde(rename = "ListaEESSPrecio")]
    lista_eess: Vec<EstacionRaw>,
}

#[derive(Debug, Deserialize)]
struct EstacionRaw {
    #[serde(rename = "IDEESS")]
    id_eess: String,
    #[serde(rename = "Rótulo")]
    rotulo: String,
    // Empty for a few stations that have closed.
    #[serde(
        rename = "Longitud (WGS84)",
        deserialize_with = "parse_spanish_float_maybe"
    )]
    longitud: Option<f64>,
    #[serde(rename = "Latitud", deserialize_with = "parse_spanish_float_maybe")]
    latitud: Option<f64>,
    #[serde(rename = "Dirección")]
    direccion: String,
    #[serde(rename = "Margen")]
    margen: String,
    #[serde(rename = "C.P.")]
    postal_code: String,
    #[serde(rename = "Horario")]
    horario: String,
    #[serde(rename = "Municipio")]
    municipio: String,
    #[serde(rename = "Localidad")]
    localidad: String,
    #[serde(rename = "Provincia")]
    provincia: String,
    #[serde(rename = "IDMunicipio")]
    id_municipio: String,
    #[serde(rename = "IDProvincia")]
    id_provincia: String,
    #[serde(rename = "IDCCAA")]
    id_ccaa: String,
    #[serde(
        rename = "Precio Gasoleo A",
        deserialize_with = "parse_spanish_float_maybe"
    )]
    precio_gasoleo_a: Option<f64>,
    #[serde(
        rename = "Precio Gasolina 95 E5",
        deserialize_with = "parse_spanish_float_maybe"
    )]
    precio_gasolina_95: Option<f64>,
}

// Función para convertir "1,779" -> 1.779
fn parse_spanish_float_maybe<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let s: String = Deserialize::deserialize(deserializer)?;
    if s.is_empty() {
        return Ok(None);
    }
    s.replace(',', ".")
        .parse::<f64>()
        .map(Some)
        .map_err(serde::de::Error::custom)
}

// --- Lógica Principal ---

fn client() -> reqwest::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent("PrecioCarburantes/1.0.0")
        .http1_only()
        .timeout(std::time::Duration::from_secs(120))
        .build()
}

/// Hosts of the Ministry's REST API, in order of preference. In December 2026 the API moved to
/// energia.serviciosmin.gob.es (same paths and JSON) and the old host started answering 503.
const API_HOSTS: [&str; 2] = [
    "https://energia.serviciosmin.gob.es",
    "https://sedeaplicaciones.minetur.gob.es",
];

/// Fetches `path` (starting with `/ServiciosRESTCarburantes/...`) from the first host that
/// answers; returns the last host's error if none does.
fn fetch(client: &reqwest::blocking::Client, path: &str) -> reqwest::Result<ApiResponse> {
    let mut result = fetch_url(client, &format!("{}{path}", API_HOSTS[0]));
    for host in &API_HOSTS[1..] {
        match &result {
            // A response that doesn't parse is a format change, not an unavailable host.
            Err(e) if !e.is_decode() => {
                eprintln!("{e}; probando {host}");
                result = fetch_url(client, &format!("{host}{path}"));
            }
            _ => break,
        }
    }
    result
}

fn fetch_url(client: &reqwest::blocking::Client, url: &str) -> reqwest::Result<ApiResponse> {
    client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()?
        .error_for_status()?
        .json()
}

/// Records that station `id` had brand `rotulo` at `fecha` (unix seconds).
fn upsert_rotulo(tx: &rusqlite::Transaction, id: i32, rotulo: &str, fecha: i64) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO estaciones_rotulos (id_estacion, rotulo, first_seen, last_seen)
            VALUES (?1, ?2, ?3, ?3)
            ON CONFLICT DO UPDATE SET
                first_seen = MIN(first_seen, excluded.first_seen),
                last_seen = MAX(last_seen, excluded.last_seen)",
    )?
    .execute(params![id, rotulo, fecha])?;
    Ok(())
}

/// A connection that waits up to a minute for another writer (a backfill, another run, the
/// site) before giving up: nobody waits on the downloader, and SQLite's default 5 s made a
/// forecast fail behind a backfill day being stored.
fn open_db() -> Result<r2d2::PooledConnection<SqliteConnectionManager>, Box<dyn Error>> {
    let conn = r2d2::Pool::new(get_connection_manager(DEFAULT_DB_PATH)?)?.get()?;
    conn.busy_timeout(std::time::Duration::from_secs(60))?;
    Ok(conn)
}

fn main_internal() -> Result<(), Box<dyn Error>> {
    let mut conn = open_db()?;

    let start = Instant::now();

    // 2. Descargar Datos
    println!("Descargando datos de la API...");
    let path = "/ServiciosRESTCarburantes/PreciosCarburantes/EstacionesTerrestres/";

    let client = client()?;
    let resp = fetch(&client, path)?;

    let num_estaciones = resp.lista_eess.len();
    if num_estaciones == 0 {
        println!("Ninguna estación encontrada");
        // This will cause the service to fail, and systemd will show it as an error
        return Err("La API devolvió 0 estaciones. Abortando para evitar registros vacíos.".into());
    }
    println!(
        "Descargadas {} estaciones en {:.2}s.",
        num_estaciones,
        start.elapsed().as_secs_f32()
    );

    // Normalizar fecha de la API (tomamos solo la parte de la fecha)
    let ahora_ts = Local::now();
    let ahora = ahora_ts.format("%Y-%m-%d %H:%M:%S").to_string();

    // 3. Inserción Eficiente (Transacción)
    let tx = conn.transaction()?;
    let fecha = ahora_ts.timestamp();

    tx.execute(
        "INSERT OR IGNORE INTO snapshots (fecha) VALUES (?1)",
        params![fecha],
    )?;

    // Precios actuales de cada estación, para guardar solo los cambios
    let mut actuales: HashMap<i32, (Option<f64>, Option<f64>)> = tx
        .prepare("SELECT id_estacion, gasoleo_a, gasolina_95 FROM precios_actuales")?
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
        .collect::<Result<_>>()?;
    let mut cambios = 0;
    let mut alerts = alerts::Alerts::load(&tx)?;

    for est in resp.lista_eess {
        let id: i32 = est.id_eess.parse().unwrap_or(0);

        // Actualizamos metadatos y gestionamos fechas de avistamiento
        // COALESCE asegura que 'first_seen' solo se escriba la primera vez
        tx.execute(
            "INSERT INTO estaciones (
                id, rotulo, direccion, margen, cp, horario, municipio, 
                localidad, provincia, id_municipio, id_provincia, id_ccaa, 
                longitud, latitud, first_seen, last_seen
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)
            ON CONFLICT(id) DO UPDATE SET 
                rotulo = excluded.rotulo,
                direccion = excluded.direccion,
                horario = excluded.horario,
                longitud = COALESCE(longitud, excluded.longitud),
                latitud = COALESCE(latitud, excluded.latitud),
                last_seen = excluded.last_seen",
            params![
                id,
                est.rotulo,
                est.direccion,
                est.margen,
                est.postal_code,
                est.horario,
                est.municipio,
                est.localidad,
                est.provincia,
                est.id_municipio,
                est.id_provincia,
                est.id_ccaa,
                est.longitud,
                est.latitud,
                ahora
            ],
        )?;

        upsert_rotulo(&tx, id, &est.rotulo, fecha)?;

        // Guardar el precio solo si la estación es nueva, vuelve a aparecer o ha cambiado
        let precios = (est.precio_gasoleo_a, est.precio_gasolina_95);
        let antes = actuales.remove(&id);
        if antes != Some(precios) {
            alerts.check(id, antes, precios);
            tx.execute(
                "INSERT OR REPLACE INTO precios (id_estacion, fecha, reportado, gasoleo_a, gasolina_95) 
                 VALUES (?1, ?2, 1, ?3, ?4)",
                params![id, fecha, precios.0, precios.1],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO precios_actuales (id_estacion, gasoleo_a, gasolina_95, ultimo_cambio)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, precios.0, precios.1, fecha],
            )?;
            cambios += 1;
        }
    }

    // Las estaciones que quedan no se han reportado en esta descarga
    for id in actuales.keys() {
        tx.execute(
            "INSERT OR REPLACE INTO precios (id_estacion, fecha, reportado) VALUES (?1, ?2, 0)",
            params![id, fecha],
        )?;
        tx.execute(
            "DELETE FROM precios_actuales WHERE id_estacion = ?1",
            params![id],
        )?;
    }

    // Precios medios por provincia en esta descarga
    tx.execute(
        "INSERT OR REPLACE INTO precios_provincia
            SELECT ?1, e.id_provincia, e.id_ccaa,
                SUM(a.gasoleo_a), COUNT(a.gasoleo_a), SUM(a.gasolina_95), COUNT(a.gasolina_95)
            FROM precios_actuales a
            JOIN estaciones e ON e.id = a.id_estacion
            GROUP BY e.id_provincia",
        params![fecha],
    )?;

    let avisos = alerts.save(&tx, fecha)?;

    tx.commit()?;
    if avisos > 0 {
        println!("{avisos} avisos de precio en cola");
    }
    println!(
        "Datos guardados correctamente para la fecha: {} ({} cambios, {} no reportadas) en {:.2}s",
        ahora,
        cambios,
        actuales.len(),
        start.elapsed().as_secs_f32()
    );

    // The prices are stored: a market source failing shouldn't fail the download.
    let from = Local::now().date_naive() - chrono::Days::new(markets::UPDATE_DAYS);
    if let Err(e) = markets::update(&mut conn, &client, from) {
        eprintln!("Mercados: {e}");
    }
    // Nor should the forecasts.
    if let Err(e) = forecast::daily(&mut conn) {
        eprintln!("Pronósticos: {e}");
    }

    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    // API keys (EIA_API_KEY), if there's a .env next to the database.
    dotenvy::dotenv().ok();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = match args.first().map(String::as_str) {
        None => main_internal(),
        Some("backfill") => backfill::run(&args[1..]),
        Some("markets") => markets::run(&args[1..]),
        Some("forecast") => forecast::run(&args[1..]),
        Some(other) => Err(format!("Comando desconocido: {other}. Uso: downloader [backfill <desde> <hasta> [segundos entre peticiones] | markets [desde] | forecast [fit]]").into()),
    };
    println!(
        "Completado con resultado {res:?} en {:.2}s",
        start.elapsed().as_secs_f32()
    );
    res
}
