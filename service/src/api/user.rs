use std::sync::Arc;

use axum::{
    Extension, Form, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
    routing::{get, post, put},
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::{
    DbPool,
    api::admin::{CertInfo, RevokeParams, parse_reason},
    auth::ClientAuth,
    certs::{CertManager, normalize_serial},
    enroll::{check_password, p12_response},
    error::AppError,
};

#[derive(Debug, Serialize)]
pub struct UserState {
    username: String,
    display_name: String,
    pub filter: String,
    roles: Vec<String>,
    pub car: CarProfile,
    /// "es" | "en"; `None` follows the browser.
    language: Option<String>,
    /// The cert this request came in with; `None` in dev mode.
    cert: Option<CurrentCert>,
}

/// The fuel planner's car settings. Every field is unset until the user saves
/// them once; the client fills in defaults.
#[derive(Debug, Serialize, Deserialize)]
pub struct CarProfile {
    /// "diesel" | "gasolina"
    fuel: Option<String>,
    /// L/100km
    consumption: Option<f64>,
    /// Liters
    tank_size: Option<f64>,
    /// Liters in the tank between which a stop should be suggested.
    stop_min: Option<f64>,
    stop_max: Option<f64>,
}

#[derive(Debug, Serialize)]
struct CurrentCert {
    label: String,
    serial: String,
    not_after: i64,
}

pub fn get_user_state(
    conn: &Connection,
    username: &str,
    roles: Vec<String>,
) -> rusqlite::Result<UserState> {
    conn.query_row(
        "
        SELECT
            username,
            display_name,
            last_filter,
            fuel,
            avg_consumption,
            tank_maximum,
            stop_min,
            stop_max,
            language
        FROM user_configs
        WHERE username = ?1

        UNION ALL

        SELECT
            ?1 AS username,
            ?1 AS display_name,
            'all' AS last_filter,
            NULL, NULL, NULL, NULL, NULL, NULL
        WHERE NOT EXISTS (
            SELECT 1 FROM user_configs WHERE username = ?1
        )
        LIMIT 1
        ",
        params![username],
        |row| {
            Ok(UserState {
                username: row.get(0)?,
                display_name: row.get(1)?,
                filter: row.get(2)?,
                roles,
                car: CarProfile {
                    fuel: row.get(3)?,
                    consumption: row.get(4)?,
                    tank_size: row.get(5)?,
                    stop_min: row.get(6)?,
                    stop_max: row.get(7)?,
                },
                language: row.get(8)?,
                cert: None,
            })
        },
    )
}

fn update_user_filter(conn: &Connection, username: &str, new_filter: &str) -> rusqlite::Result<()> {
    conn.execute(
        "
        INSERT INTO user_configs (username, display_name, last_filter)
        VALUES (?1, ?1, ?2)
        ON CONFLICT(username) DO UPDATE
        SET last_filter = excluded.last_filter
        ",
        params![username, new_filter],
    )?;

    Ok(())
}

fn update_user_car(conn: &Connection, username: &str, car: &CarProfile) -> rusqlite::Result<()> {
    conn.execute(
        "
        INSERT INTO user_configs
            (username, display_name, last_filter, fuel, avg_consumption, tank_maximum, stop_min, stop_max)
        VALUES (?1, ?1, 'all', ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(username) DO UPDATE
        SET fuel = excluded.fuel,
            avg_consumption = excluded.avg_consumption,
            tank_maximum = excluded.tank_maximum,
            stop_min = excluded.stop_min,
            stop_max = excluded.stop_max
        ",
        params![
            username,
            car.fuel,
            car.consumption,
            car.tank_size,
            car.stop_min,
            car.stop_max
        ],
    )?;

    Ok(())
}

fn update_user_language(
    conn: &Connection,
    username: &str,
    language: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "
        INSERT INTO user_configs (username, display_name, last_filter, language)
        VALUES (?1, ?1, 'all', ?2)
        ON CONFLICT(username) DO UPDATE
        SET language = excluded.language
        ",
        params![username, language],
    )?;

    Ok(())
}

fn update_user_display_name(
    conn: &Connection,
    username: &str,
    display_name: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "
        INSERT INTO user_configs (username, display_name, last_filter)
        VALUES (?1, ?2, 'all')
        ON CONFLICT(username) DO UPDATE
        SET display_name = excluded.display_name
        ",
        params![username, display_name],
    )?;

    Ok(())
}

async fn user_state(
    State(pool): State<DbPool>,
    auth: ClientAuth,
) -> Result<Json<UserState>, AppError> {
    let conn = pool.get()?;
    let mut state = get_user_state(&conn, &auth.username, auth.roles.clone())?;
    state.cert = auth
        .serial
        .zip(auth.not_after)
        .map(|(serial, not_after)| CurrentCert {
            label: auth.label,
            serial,
            not_after: not_after.unix_timestamp(),
        });
    Ok(Json(state))
}

#[derive(Debug, Deserialize)]
struct PutDisplayName {
    display_name: String,
}

async fn set_user_display_name(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Json(params): Json<PutDisplayName>,
) -> Result<StatusCode, AppError> {
    let conn = pool.get()?;
    update_user_display_name(&conn, &auth.username, &params.display_name)?;
    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize)]
struct PutFilter {
    filter: String,
}

async fn set_filter(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Json(params): Json<PutFilter>,
) -> Result<StatusCode, AppError> {
    let conn = pool.get()?;
    update_user_filter(&conn, &auth.username, &params.filter)?;
    Ok(StatusCode::OK)
}

async fn set_car(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Json(car): Json<CarProfile>,
) -> Result<StatusCode, AppError> {
    if car
        .fuel
        .as_deref()
        .is_some_and(|f| f != "diesel" && f != "gasolina")
    {
        return Err(AppError::BadRequest(
            "fuel must be \"diesel\" or \"gasolina\"".into(),
        ));
    }
    let values = [car.consumption, car.tank_size, car.stop_min, car.stop_max];
    if values.iter().flatten().any(|v| !v.is_finite() || *v < 0.0) {
        return Err(AppError::BadRequest(
            "Car values must be non-negative numbers".into(),
        ));
    }
    let conn = pool.get()?;
    update_user_car(&conn, &auth.username, &car)?;
    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize)]
struct PutLanguage {
    /// "es" | "en", or null to follow the browser.
    language: Option<String>,
}

async fn set_language(
    State(pool): State<DbPool>,
    auth: ClientAuth,
    Json(params): Json<PutLanguage>,
) -> Result<StatusCode, AppError> {
    if params
        .language
        .as_deref()
        .is_some_and(|l| l != "es" && l != "en")
    {
        return Err(AppError::BadRequest(
            "language must be \"es\", \"en\" or null".into(),
        ));
    }
    let conn = pool.get()?;
    update_user_language(&conn, &auth.username, params.language.as_deref())?;
    Ok(StatusCode::OK)
}

#[derive(Serialize)]
struct MyCert {
    #[serde(flatten)]
    cert: CertInfo,
    /// The cert this request came in with.
    current: bool,
}

async fn my_certs(
    Extension(certs): Extension<Arc<CertManager>>,
    auth: ClientAuth,
) -> Json<Vec<MyCert>> {
    Json(
        certs
            .certs_for(&auth.username)
            .await
            .into_iter()
            .map(|c| MyCert {
                current: auth.serial.as_deref() == Some(c.serial.as_str()),
                cert: CertInfo::from(c),
            })
            .collect(),
    )
}

/// Revoke one of your own devices (e.g. a lost phone).
async fn revoke_my_cert(
    Extension(certs): Extension<Arc<CertManager>>,
    auth: ClientAuth,
    Path(serial): Path<String>,
    params: Option<Json<RevokeParams>>,
) -> Result<StatusCode, AppError> {
    let serial = normalize_serial(&serial);
    match certs.lookup(&serial).await {
        Some(cert) if cert.cn == auth.username => {}
        // Same answer whether it doesn't exist or isn't yours.
        _ => return Err(AppError::FileNotFound),
    }
    let Json(params) = params.unwrap_or_default();
    certs
        .revoke_cert(&serial, parse_reason(params.reason.as_deref()))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct RenewForm {
    password: String,
    password2: String,
    /// New label; defaults to the current cert's.
    label: Option<String>,
}

/// Issues a replacement for the cert this request came in with. The old one
/// stays valid until it expires, so a failed import can't lock anyone out.
async fn renew_cert(
    Extension(certs): Extension<Arc<CertManager>>,
    auth: ClientAuth,
    Form(form): Form<RenewForm>,
) -> Result<Response, AppError> {
    check_password(&form.password, &form.password2)?;
    let Some(serial) = auth.serial.as_deref() else {
        return Err(AppError::BadRequest(
            "No client certificate to renew".into(),
        ));
    };
    let label = form
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .unwrap_or(&auth.label);

    let issued = certs
        .issue_p12(&auth.username, label, Some(serial), &form.password)
        .await?;
    Ok(p12_response(label, issued.p12))
}

pub fn get_router() -> Router<DbPool> {
    Router::new()
        .route("/state", get(user_state))
        .route("/certs", get(my_certs))
        .route("/certs/{serial}/revoke", post(revoke_my_cert))
        .route("/cert/renew", post(renew_cert))
        .route("/name/display", put(set_user_display_name))
        .route("/filter", put(set_filter))
        .route("/car", put(set_car))
        .route("/language", put(set_language))
}
