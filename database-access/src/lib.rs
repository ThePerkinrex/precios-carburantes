use std::{path::Path, time::Instant};

use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

const MIGRATIONS: &[&[&str]] = &[
    &[
        "CREATE TABLE IF NOT EXISTS estaciones (
            id INTEGER PRIMARY KEY,
            rotulo TEXT,
            direccion TEXT,
            margen TEXT,
            cp TEXT,
            horario TEXT,
            municipio TEXT,
            localidad TEXT,
            provincia TEXT,
            id_municipio TEXT,
            id_provincia TEXT,
            id_ccaa TEXT,
            longitud REAL,
            latitud REAL,
            first_seen TEXT,
            last_seen TEXT
        )",
        "CREATE TABLE IF NOT EXISTS precios (
            fecha TEXT,
            id_estacion INTEGER,
            gasoleo_a REAL,
            gasolina_95 REAL,
            PRIMARY KEY (fecha, id_estacion),
            FOREIGN KEY (id_estacion) REFERENCES estaciones(id)
        )",
    ],
    &[
        "CREATE INDEX IF NOT EXISTS idx_estaciones_coords ON estaciones(latitud, longitud)",
        "CREATE INDEX IF NOT EXISTS idx_precios_estacion_fecha ON precios(id_estacion, fecha)",
        "CREATE INDEX IF NOT EXISTS idx_estaciones_municipio ON estaciones(municipio)",
        "CREATE INDEX IF NOT EXISTS idx_estaciones_rotulo ON estaciones(rotulo)",
    ],
    &["CREATE INDEX IF NOT EXISTS idx_precios_fecha_solo ON precios(fecha)"],
    &["CREATE TABLE IF NOT EXISTS user_configs (
            username TEXT PRIMARY KEY,
            display_name TEXT NOT NULL,
            last_filter TEXT NOT NULL DEFAULT 'all'
        )"],
    &[
        "CREATE TABLE IF NOT EXISTS user_roles (
            username TEXT NOT NULL,
            role TEXT NOT NULL,
            PRIMARY KEY (username, role)
        )",
        "CREATE INDEX IF NOT EXISTS idx_user_roles_username ON user_roles(username)",
    ], // Index 4: New migration
    &[
        "CREATE TABLE IF NOT EXISTS routes (
            hash TEXT NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (hash)
        )",
        "CREATE TABLE IF NOT EXISTS route_searches (
            hash TEXT NOT NULL,
            route_index INTEGER NOT NULL,
            username TEXT NOT NULL,
            PRIMARY KEY (hash, username),
            FOREIGN KEY (username) REFERENCES user_configs(username),
            FOREIGN KEY (hash) REFERENCES routes(hash)
        )",
        "CREATE INDEX IF NOT EXISTS idx_route_searches_user ON route_searches(username)",
    ],
    &[
        "ALTER TABLE user_configs ADD COLUMN tank_maximum REAL",
        "ALTER TABLE user_configs ADD COLUMN avg_consumption REAL",
    ],
    &["CREATE TABLE IF NOT EXISTS enrollments (
            token_hash TEXT PRIMARY KEY,
            cn TEXT NOT NULL,
            label TEXT NOT NULL,
            created_by TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            used_at INTEGER,
            used_serial TEXT
        )"],
    // Store prices only when they change, instead of one row per station per download.
    // fecha goes from local-time text ("%Y-%m-%d %H:%M:%S") to unix seconds, which is much smaller.
    //
    // - snapshots: the time of every download.
    // - precios: a station's prices from `fecha` until its next row. A row is written when a
    //   station first appears, reappears, or any price changes (NULL included). A row with
    //   reportado = 0 means the station stopped appearing in downloads (its prices are NULL).
    //   Clustered on (id_estacion, fecha): every query on it is per station.
    // - precios_actuales: the prices of the stations present in the latest snapshot.
    // - precios_provincia: per snapshot and province, the sum and count of every fuel's prices,
    //   so average prices for any area are a quick SUM(suma) / SUM(n).
    &[
        "CREATE TABLE snapshots (fecha INTEGER PRIMARY KEY)",
        "INSERT INTO snapshots (fecha)
            SELECT DISTINCT CAST(strftime('%s', fecha, 'utc') AS INTEGER) FROM precios ORDER BY 1",
        "CREATE TABLE precios_provincia (
            fecha INTEGER NOT NULL,
            id_provincia TEXT NOT NULL,
            id_ccaa TEXT NOT NULL,
            suma_gasoleo_a REAL,
            n_gasoleo_a INTEGER NOT NULL,
            suma_gasolina_95 REAL,
            n_gasolina_95 INTEGER NOT NULL,
            PRIMARY KEY (fecha, id_provincia)
        ) WITHOUT ROWID",
        "INSERT INTO precios_provincia
            SELECT CAST(strftime('%s', p.fecha, 'utc') AS INTEGER), e.id_provincia, e.id_ccaa,
                SUM(p.gasoleo_a), COUNT(p.gasoleo_a), SUM(p.gasolina_95), COUNT(p.gasolina_95)
            FROM precios p
            JOIN estaciones e ON e.id = p.id_estacion
            GROUP BY p.fecha, e.id_provincia",
        "CREATE TABLE precios_new (
            id_estacion INTEGER NOT NULL,
            fecha INTEGER NOT NULL,
            reportado INTEGER NOT NULL,
            gasoleo_a REAL,
            gasolina_95 REAL,
            PRIMARY KEY (id_estacion, fecha),
            FOREIGN KEY (id_estacion) REFERENCES estaciones(id)
        ) WITHOUT ROWID",
        // n numbers the snapshots, so a gap in a station's n sequence means it wasn't reported.
        // Keep the rows that start a run or change a price, and add a reportado = 0 row at the
        // snapshot after the end of every run that isn't the latest snapshot.
        "INSERT INTO precios_new (id_estacion, fecha, reportado, gasoleo_a, gasolina_95)
            WITH sn AS (
                SELECT fecha, row_number() OVER (ORDER BY fecha) AS n FROM snapshots
            ),
            p AS (
                SELECT p.id_estacion, sn.fecha, sn.n, p.gasoleo_a AS a, p.gasolina_95 AS b
                FROM precios p
                JOIN sn ON sn.fecha = CAST(strftime('%s', p.fecha, 'utc') AS INTEGER)
            ),
            l AS (
                SELECT *, lag(n) OVER w AS pn, lag(a) OVER w AS pa, lag(b) OVER w AS pb,
                    lead(n) OVER w AS nn
                FROM p
                WINDOW w AS (PARTITION BY id_estacion ORDER BY n)
            )
            SELECT id_estacion, fecha, 1, a, b FROM l
                WHERE pn IS NULL OR pn <> n - 1 OR a IS NOT pa OR b IS NOT pb
            UNION ALL
            SELECT l.id_estacion, sn.fecha, 0, NULL, NULL FROM l
                JOIN sn ON sn.n = l.n + 1
                WHERE l.nn IS NULL OR l.nn <> l.n + 1
            ORDER BY 1, 2",
        "DROP TABLE precios",
        "ALTER TABLE precios_new RENAME TO precios",
        "CREATE TABLE precios_actuales (
            id_estacion INTEGER PRIMARY KEY,
            gasoleo_a REAL,
            gasolina_95 REAL,
            FOREIGN KEY (id_estacion) REFERENCES estaciones(id)
        )",
        "INSERT INTO precios_actuales (id_estacion, gasoleo_a, gasolina_95)
            SELECT p.id_estacion, p.gasoleo_a, p.gasolina_95
            FROM estaciones e
            CROSS JOIN precios p ON p.id_estacion = e.id
                AND p.fecha = (SELECT MAX(fecha) FROM precios q WHERE q.id_estacion = e.id)
            WHERE p.reportado = 1",
    ],
    // Saved trips (a route plus the user's review of its stations) and route history.
    //
    // - trips: private to `username`. `id` is random hex, so it can't be guessed or counted.
    // - trip_blacklist: stations the owner excluded from that trip's plans.
    // - trip_shares: single-use share links. Only the token's hash is stored; the first user
    //   to open the link becomes `claimed_by` and gets read access to the trip.
    // - route_searches: the routes each user searched. Replaces the never-used table of the
    //   same name. Routes are private: a user can only open one they searched, or one of a
    //   trip they own or claimed. `last_route_idx` is the alternative they last opened.
    // - user_configs gets the rest of the car profile used by the fuel planner.
    &[
        "DROP TABLE IF EXISTS route_searches",
        "CREATE TABLE trips (
            id TEXT PRIMARY KEY,
            username TEXT NOT NULL,
            hash TEXT NOT NULL REFERENCES routes(hash),
            route_idx INTEGER NOT NULL,
            name TEXT NOT NULL,
            max_distance REAL,
            created_at INTEGER NOT NULL,
            last_used_at INTEGER NOT NULL
        )",
        "CREATE INDEX idx_trips_username ON trips(username)",
        "CREATE TABLE trip_blacklist (
            trip_id TEXT NOT NULL REFERENCES trips(id) ON DELETE CASCADE,
            station_id INTEGER NOT NULL,
            PRIMARY KEY (trip_id, station_id)
        )",
        "CREATE TABLE trip_shares (
            token_hash TEXT PRIMARY KEY,
            trip_id TEXT NOT NULL REFERENCES trips(id) ON DELETE CASCADE,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            claimed_by TEXT,
            claimed_at INTEGER
        )",
        "CREATE INDEX idx_trip_shares_trip ON trip_shares(trip_id)",
        "CREATE INDEX idx_trip_shares_claimed_by ON trip_shares(claimed_by)",
        "CREATE TABLE route_searches (
            username TEXT NOT NULL,
            hash TEXT NOT NULL REFERENCES routes(hash),
            searched_at INTEGER NOT NULL,
            last_used_at INTEGER NOT NULL,
            last_route_idx INTEGER,
            PRIMARY KEY (username, hash)
        )",
        "CREATE INDEX idx_route_searches_hash ON route_searches(hash)",
        "CREATE INDEX idx_trips_hash ON trips(hash)",
        "ALTER TABLE user_configs ADD COLUMN fuel TEXT",
        "ALTER TABLE user_configs ADD COLUMN stop_min REAL",
        "ALTER TABLE user_configs ADD COLUMN stop_max REAL",
    ],
    // The UI language the user picked ("es" | "en"); NULL follows the browser.
    &["ALTER TABLE user_configs ADD COLUMN language TEXT"],
    // History from the Ministry's historical endpoint (`downloader backfill`).
    //
    // - snapshots.backfill = 1: a day's closing prices, stored at 23:59:59 local time of that
    //   day. There is one per day, and they only list public stations (no cooperatives or
    //   fleet-only ones), about 6% fewer than the live downloads.
    // - estaciones_rotulos: every brand a station has had, and when it was first and last seen
    //   with it (unix seconds), since an ID can change owner or brand. Only live downloads write
    //   it: the historical endpoint returns every station's current brand, whatever the day.
    &[
        "ALTER TABLE snapshots ADD COLUMN backfill INTEGER NOT NULL DEFAULT 0",
        "CREATE TABLE estaciones_rotulos (
            id_estacion INTEGER NOT NULL REFERENCES estaciones(id),
            rotulo TEXT NOT NULL,
            first_seen INTEGER NOT NULL,
            last_seen INTEGER NOT NULL,
            PRIMARY KEY (id_estacion, rotulo)
        ) WITHOUT ROWID",
        "INSERT INTO estaciones_rotulos
            SELECT id, rotulo, CAST(strftime('%s', first_seen, 'utc') AS INTEGER),
                CAST(strftime('%s', last_seen, 'utc') AS INTEGER)
            FROM estaciones WHERE rotulo IS NOT NULL",
    ],
    // Daily market series for forecasting (`downloader markets`): one value per series and
    // day. `serie` is "<source>:<id>" (e.g. "ecb:USD" for dollars per euro, "eia:RBRTE" for
    // Brent in $/bbl). `visto` is when the value was first stored (unix seconds), to measure
    // each source's publication delay; revisions update `valor` but keep `visto`.
    &["CREATE TABLE mercados (
            serie TEXT NOT NULL,
            fecha TEXT NOT NULL,
            valor REAL NOT NULL,
            visto INTEGER NOT NULL,
            PRIMARY KEY (serie, fecha)
        ) WITHOUT ROWID"],
    // Price forecasts (`downloader forecast`, see downloader/src/forecast).
    //
    // - modelos: each fitted model's coefficients as JSON, by name ("nacional:<fuel>:<h>",
    //   "estaciones:<fuel>:<h>"), and when it was fitted (unix seconds).
    // - pronosticos: Spain's average pump price from the end of day `origen` (YYYY-MM-DD) to h
    //   days later: the price at `origen`, the expected change and its 80 % interval, in €/L.
    //   Kept, to score them later.
    // - pronosticos_estaciones: each station's probabilities that its price is lower, the same
    //   or higher (by 0.0005 €/L) h days after `origen`. Only the latest run.
    &[
        "CREATE TABLE modelos (
            nombre TEXT PRIMARY KEY,
            ajustado INTEGER NOT NULL,
            datos TEXT NOT NULL
        )",
        "CREATE TABLE pronosticos (
            origen TEXT NOT NULL,
            combustible TEXT NOT NULL,
            horizonte INTEGER NOT NULL,
            precio REAL NOT NULL,
            cambio REAL NOT NULL,
            bajo REAL NOT NULL,
            alto REAL NOT NULL,
            creado INTEGER NOT NULL,
            PRIMARY KEY (origen, combustible, horizonte)
        ) WITHOUT ROWID",
        "CREATE TABLE pronosticos_estaciones (
            id_estacion INTEGER NOT NULL,
            combustible TEXT NOT NULL,
            horizonte INTEGER NOT NULL,
            origen TEXT NOT NULL,
            baja REAL NOT NULL,
            igual REAL NOT NULL,
            sube REAL NOT NULL,
            PRIMARY KEY (id_estacion, combustible, horizonte)
        ) WITHOUT ROWID",
    ],
    // The stations each user saved or hid everywhere (`kind` 'saved' | 'hidden'), with an
    // optional nickname. Private to `username`; a station is in at most one of the two lists.
    &["CREATE TABLE user_stations (
            username TEXT NOT NULL,
            station_id INTEGER NOT NULL REFERENCES estaciones(id),
            kind TEXT NOT NULL CHECK (kind IN ('saved', 'hidden')),
            nickname TEXT,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (username, station_id)
        ) WITHOUT ROWID"],
    // When each station's current prices were first seen (unix seconds): when they last
    // changed, or the station came back to the list. Saves /api/prices from looking it up in
    // the whole price history.
    &[
        "ALTER TABLE precios_actuales ADD COLUMN ultimo_cambio INTEGER",
        "UPDATE precios_actuales SET ultimo_cambio = (
            SELECT MAX(q.fecha) FROM precios q
            WHERE q.id_estacion = precios_actuales.id_estacion AND q.reportado = 1
        )",
    ],
    // Price alerts and where to send them. All private to `username`.
    //
    // - price_alerts: a saved station, a fuel and when to tell the user: 'any_drop', 'drop_by'
    //   (`value` cents) or 'below' (`value` €/l). `ref_price` is drop_by's state: the price when
    //   the rule was made or last fired, which the drop is measured from.
    // - notification_channels: where a user's notifications go. `address` identifies the
    //   destination (a Web Push endpoint, or a Telegram chat later on); `config` is the rest as
    //   JSON (the subscription's keys). `failures` counts failed sends in a row.
    // - notification_outbox: what the downloader found, for the service to send. `body` is
    //   JSON (the alerts that fired); it's rendered per channel when sent.
    &[
        "CREATE TABLE price_alerts (
            id INTEGER PRIMARY KEY,
            username TEXT NOT NULL,
            station_id INTEGER NOT NULL REFERENCES estaciones(id),
            fuel TEXT NOT NULL CHECK (fuel IN ('gasoleo_a', 'gasolina_95')),
            kind TEXT NOT NULL CHECK (kind IN ('any_drop', 'drop_by', 'below')),
            value REAL,
            ref_price REAL,
            created_at INTEGER NOT NULL,
            UNIQUE (username, station_id, fuel, kind)
        )",
        "CREATE INDEX idx_price_alerts_station ON price_alerts(station_id)",
        "CREATE TABLE notification_channels (
            id INTEGER PRIMARY KEY,
            username TEXT NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('webpush', 'telegram')),
            address TEXT NOT NULL,
            label TEXT NOT NULL,
            config TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            last_ok_at INTEGER,
            failures INTEGER NOT NULL DEFAULT 0,
            UNIQUE (kind, address)
        )",
        "CREATE INDEX idx_notification_channels_user ON notification_channels(username)",
        "CREATE TABLE notification_outbox (
            id INTEGER PRIMARY KEY,
            username TEXT NOT NULL,
            fecha INTEGER NOT NULL,
            body TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            sent_at INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            next_attempt_at INTEGER NOT NULL
        )",
        "CREATE INDEX idx_notification_outbox_pending ON notification_outbox(next_attempt_at)
            WHERE sent_at IS NULL",
    ],
    // Why each national forecast is what it is, and the price it's about.
    //
    // - pronosticos.explicacion: the forecast change split by input group, and the facts
    //   behind them, as JSON (national::Explanation in downloader/src/forecast).
    // - precios_netos: Spain's average pump price without taxes each day (the stations under
    //   the general taxes, as the forecast sees it), in €/L, to chart against wholesale prices.
    &[
        "ALTER TABLE pronosticos ADD COLUMN explicacion TEXT",
        "CREATE TABLE precios_netos (
            combustible TEXT NOT NULL,
            fecha TEXT NOT NULL,
            neto REAL NOT NULL,
            PRIMARY KEY (combustible, fecha)
        ) WITHOUT ROWID",
    ],
    // The extra meters and seconds of stopping at a station instead of staying on the route,
    // as OSRM gives them. A cache: it goes with its route.
    &["CREATE TABLE route_detours (
            hash TEXT NOT NULL REFERENCES routes(hash) ON DELETE CASCADE,
            route_idx INTEGER NOT NULL,
            station_id INTEGER NOT NULL,
            distance REAL NOT NULL,
            duration REAL NOT NULL,
            PRIMARY KEY (hash, route_idx, station_id)
        ) WITHOUT ROWID"],
    // What the co-pilot offers whoever the trip is shared with, as JSON (CopilotSetup in
    // service/src/api/trips.rs). NULL until the owner sets it up.
    &["ALTER TABLE trips ADD COLUMN copilot TEXT"],
];

pub const DEFAULT_DB_PATH: &str = "precios_carburantes.db";

fn get_hash(mig: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for statement in mig {
        hasher.update(statement.as_bytes());
    }
    let result = hasher.finalize();
    result.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn get_migration_hashes() -> impl Iterator<Item = (usize, String)> {
    MIGRATIONS.iter().map(|&x| get_hash(x)).enumerate()
}

/// Per-connection settings: only journal_mode is stored in the database file.
fn configure(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
    ",
    )
}

fn apply_migrations(conn: &mut Connection) -> rusqlite::Result<()> {
    eprintln!("Applying migrations");
    let start = Instant::now();
    let mut applied_any = false;
    let mut tx = conn.transaction()?;

    tx.execute(
        "CREATE TABLE IF NOT EXISTS migrations (
            id INTEGER PRIMARY KEY,
            migration_hash TEXT
        )",
        [],
    )?;

    for (i, &mig) in MIGRATIONS.iter().enumerate() {
        let i = i as i64;
        let hash = get_hash(mig);

        let old_hash: Option<String> = tx
            .query_one(
                "SELECT migration_hash FROM migrations WHERE id = ?",
                params![&i],
                |row| row.get("migration_hash"),
            )
            .optional()?;

        if let Some(old_hash) = old_hash {
            if hash != old_hash {
                panic!(
                    "Non matching hashes ({:?} vs applied {:?}) for migration {}: {:?}",
                    hash, old_hash, i as u64, mig
                )
            } else {
                eprintln!(
                    "Migration {} with hash {:?} already applied",
                    i as u64, hash
                );
            }
        } else {
            eprintln!("Applying migration {} with hash {:?}", i as u64, hash);
            let mig_start = Instant::now();
            let savepoint = tx.savepoint()?;
            for x in mig {
                savepoint.execute(x, params![])?;
            }
            savepoint.execute(
                "INSERT INTO migrations (id, migration_hash) VALUES (?1, ?2)",
                params![i, hash],
            )?;
            savepoint.commit()?;
            eprintln!(
                "Applied migration {} in {:.2}s",
                i as u64,
                mig_start.elapsed().as_secs_f32()
            );
            applied_any = true;
        }
    }

    tx.commit()?;

    // Migrations may free a lot of pages (e.g. table rebuilds); VACUUM can't run inside
    // a transaction, so reclaim the space here. Only when a tenth of the file is free: it
    // rewrites the whole database, minutes on the Pi, and the service doesn't listen until
    // it's done.
    let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    if applied_any && free * 10 >= pages {
        eprintln!("Vacuuming database");
        let vacuum_start = Instant::now();
        conn.execute_batch("VACUUM")?;
        eprintln!(
            "Vacuumed database in {:.2}s",
            vacuum_start.elapsed().as_secs_f32()
        );
    }

    eprintln!("Migrations done in {:.2}s", start.elapsed().as_secs_f32());

    Ok(())
}

pub fn get_connection_manager<P: AsRef<Path>>(db: P) -> rusqlite::Result<SqliteConnectionManager> {
    // Migrate once, before the pool opens any connection: the pool's connections only need
    // the per-connection settings.
    let mut conn = Connection::open(&db)?;
    configure(&mut conn)?;
    apply_migrations(&mut conn)?;
    Ok(SqliteConnectionManager::file(db).with_init(configure))
}
