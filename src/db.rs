use crate::paths;
use crate::providers::{ProviderSnapshot, QuotaWindow, SnapshotSource, WindowStatus};
use crate::telemetry::FallbackInfo;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct RequestLog {
    pub key_name: String,
    pub key_prefix: String,
    pub client: String,
    pub model: Option<String>,
    pub endpoint: String,
    pub status_code: u16,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub quota_metric: Option<String>,
    pub retry_delay_seconds: Option<f64>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct KeyStats {
    pub key_name: String,
    pub total_requests: i64,
    pub total_tokens: i64,
    pub count_200: i64,
    pub count_429: i64,
    pub count_other: i64,
    pub last_429_time: Option<String>,
    pub last_quota_metric: Option<String>,
    pub last_retry_delay: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct ClientStats {
    pub client: String,
    pub total_requests: i64,
    pub total_tokens: i64,
    pub count_200: i64,
    pub count_429: i64,
    pub count_other: i64,
}

#[derive(Debug, Clone)]
pub struct ModelStats {
    pub model: String,
    pub total_requests: i64,
    pub total_tokens: i64,
    pub count_200: i64,
    pub count_429: i64,
    pub count_other: i64,
}

pub struct ErrorLog {
    pub request_id: i64,
    pub key_name: String,
    pub client: String,
    pub model: Option<String>,
    pub endpoint: String,
    pub status_code: u16,
    pub req_headers: String,
    pub resp_headers: String,
    pub req_metadata: String,
    pub resp_metadata: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub session_id: String,
    pub harness: String,
    pub provider: String,
    pub model: Option<String>,
    pub workspace: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderEvent {
    pub ts: i64,
    pub provider: String,
    pub harness: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub model_class: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub thinking_tokens: Option<i64>,
    pub latency_ms: Option<i64>,
    pub exit_code: Option<i32>,
    pub status_code: Option<u16>,
    pub saturated: bool,
    pub fallback_detected: Option<String>,
    pub error_kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationModel {
    pub provider: String,
    pub model_class: String,
    pub window_name: String,
    pub window_secs: i64,
    pub estimated_cap_tokens: f64,
    pub ewma_tokens_per_turn: f64,
    pub ewma_alpha: f64,
    pub last_saturation_ts: Option<i64>,
    pub last_calibrated_at: i64,
    pub samples: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderEventSummary {
    pub provider: String,
    pub harness: String,
    pub total_events: i64,
    pub total_tokens: i64,
    pub saturated_count: i64,
    pub avg_latency_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaAnchor {
    pub provider: String,
    pub pct_remaining: f64,
    pub reset_at: i64,
    pub window_secs: i64,
    pub anchored_at: i64,
    pub drift_tokens: i64,
}

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn db_path() -> Result<PathBuf> {
        paths::db_path()
    }

    pub fn open() -> Result<Self> {
        let path = Self::db_path()?;
        Self::open_path(&path)
    }

    pub fn open_path(path: &std::path::Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open sqlite database at {}", path.display()))?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.configure_pragmas()?;
        db.init_schema()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.configure_pragmas()?;
        db.init_schema()?;
        Ok(db)
    }

    fn configure_pragmas(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA foreign_keys = ON;
            "#,
        )?;
        Ok(())
    }

    pub fn journal_mode(&self) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        Ok(mode)
    }

    pub fn user_version(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let ver: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        Ok(ver)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                key_name TEXT NOT NULL,
                key_prefix TEXT NOT NULL,
                client TEXT NOT NULL,
                model TEXT,
                endpoint TEXT NOT NULL,
                status_code INTEGER NOT NULL,
                prompt_tokens INTEGER,
                completion_tokens INTEGER,
                total_tokens INTEGER,
                quota_metric TEXT,
                retry_delay_seconds REAL,
                error_message TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_requests_key_timestamp
                ON requests(key_name, timestamp);

            CREATE TABLE IF NOT EXISTS errors (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                request_id INTEGER NOT NULL REFERENCES requests(id),
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                key_name TEXT NOT NULL,
                client TEXT NOT NULL,
                model TEXT,
                endpoint TEXT NOT NULL,
                status_code INTEGER NOT NULL,
                req_headers TEXT NOT NULL,
                resp_headers TEXT NOT NULL,
                req_metadata TEXT NOT NULL,
                resp_metadata TEXT,
                error_message TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_errors_request_id ON errors(request_id);
            CREATE INDEX IF NOT EXISTS idx_errors_status ON errors(status_code);

            CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                harness TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT,
                workspace TEXT,
                updated_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_updated_at ON sessions(updated_at);

            CREATE TABLE IF NOT EXISTS quota_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider TEXT NOT NULL,
                account TEXT NOT NULL,
                bucket TEXT NOT NULL,
                remaining_pct REAL NOT NULL,
                used_raw REAL,
                max_raw REAL,
                unit TEXT,
                status TEXT NOT NULL,
                resets_at TEXT,
                fetched_at INTEGER NOT NULL,
                source TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_quota_snapshots_lookup
                ON quota_snapshots(provider, bucket, fetched_at DESC);

            CREATE TABLE IF NOT EXISTS provider_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL,
                provider TEXT NOT NULL,
                harness TEXT NOT NULL,
                session_id TEXT,
                model TEXT,
                model_class TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                thinking_tokens INTEGER,
                latency_ms INTEGER,
                exit_code INTEGER,
                status_code INTEGER,
                saturated INTEGER NOT NULL DEFAULT 0,
                fallback_detected TEXT,
                error_kind TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_provider_events_window
                ON provider_events(provider, model_class, ts DESC);

            CREATE TABLE IF NOT EXISTS calibration_models (
                provider TEXT NOT NULL,
                model_class TEXT NOT NULL,
                window_name TEXT NOT NULL,
                window_secs INTEGER NOT NULL,
                estimated_cap_tokens REAL NOT NULL,
                ewma_tokens_per_turn REAL NOT NULL,
                ewma_alpha REAL NOT NULL DEFAULT 0.3,
                last_saturation_ts INTEGER,
                last_calibrated_at INTEGER NOT NULL,
                samples INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (provider, model_class, window_name)
            );

            CREATE TABLE IF NOT EXISTS quota_anchors (
                provider TEXT PRIMARY KEY,
                pct_remaining REAL NOT NULL,
                reset_at INTEGER NOT NULL,
                window_secs INTEGER NOT NULL DEFAULT 604800,
                anchored_at INTEGER NOT NULL,
                drift_tokens INTEGER NOT NULL DEFAULT 0
            );
            "#,
        )?;

        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version < 2 {
            conn.execute_batch("PRAGMA user_version = 2;")?;
        }
        Ok(())
    }

    pub fn upsert_session(&self, session: &SessionRecord, ttl_secs: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let cutoff = session.updated_at.saturating_sub(ttl_secs);
        tx.execute("DELETE FROM sessions WHERE updated_at < ?1", [cutoff])?;
        tx.execute(
            r#"
            INSERT INTO sessions (session_id, harness, provider, model, workspace, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(session_id) DO UPDATE SET
                harness = excluded.harness,
                provider = excluded.provider,
                model = excluded.model,
                workspace = excluded.workspace,
                updated_at = excluded.updated_at
            "#,
            params![
                session.session_id,
                session.harness,
                session.provider,
                session.model,
                session.workspace,
                session.updated_at,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            r#"
            SELECT session_id, harness, provider, model, workspace, updated_at
            FROM sessions
            WHERE session_id = ?1
            "#,
            [session_id],
            |row| {
                Ok(SessionRecord {
                    session_id: row.get(0)?,
                    harness: row.get(1)?,
                    provider: row.get(2)?,
                    model: row.get(3)?,
                    workspace: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            },
        )
        .optional()
        .context("failed to query session")
    }

    pub fn record_snapshot(&self, snapshot: &ProviderSnapshot, fetched_at: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for w in &snapshot.windows {
            tx.execute(
                r#"
                INSERT INTO quota_snapshots (
                    provider, account, bucket, remaining_pct, used_raw, max_raw,
                    unit, status, resets_at, fetched_at, source
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                "#,
                params![
                    snapshot.provider,
                    snapshot.account,
                    w.name,
                    w.remaining_pct,
                    w.used_raw,
                    w.max_raw,
                    w.unit,
                    w.status.as_str(),
                    w.resets_at,
                    fetched_at,
                    snapshot.source.as_str(),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn latest_snapshot(
        &self,
        provider: &str,
        max_age_secs: i64,
        now: i64,
    ) -> Result<Option<ProviderSnapshot>> {
        let conn = self.conn.lock().unwrap();
        let min_ts = now.saturating_sub(max_age_secs);
        let latest_ts: Option<i64> = conn
            .query_row(
                r#"
                SELECT MAX(fetched_at)
                FROM quota_snapshots
                WHERE provider = ?1 AND fetched_at >= ?2
                "#,
                params![provider, min_ts],
                |row| row.get(0),
            )
            .context("failed to query latest snapshot timestamp")?;

        let Some(fetched_at) = latest_ts else {
            return Ok(None);
        };

        load_snapshot_at(&conn, provider, fetched_at)
    }

    pub fn latest_fallbacks(
        &self,
        exclude_provider: &str,
        max_age_secs: i64,
        now: i64,
    ) -> Result<Vec<FallbackInfo>> {
        let conn = self.conn.lock().unwrap();
        let min_ts = now.saturating_sub(max_age_secs);

        let mut stmt = conn.prepare(
            r#"
            SELECT provider, MAX(fetched_at)
            FROM quota_snapshots
            WHERE provider != ?1 AND fetched_at >= ?2
            GROUP BY provider
            "#,
        )?;
        let providers: Vec<(String, i64)> = stmt
            .query_map(params![exclude_provider, min_ts], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut fallbacks = Vec::new();
        for (provider, fetched_at) in providers {
            if let Some(snap) = load_snapshot_at(&conn, &provider, fetched_at)? {
                let remaining = snap.binding_remaining_pct();
                let any_limited = snap
                    .windows
                    .iter()
                    .any(|w| w.status == WindowStatus::RateLimited);
                if remaining > 0.0 && !any_limited {
                    fallbacks.push(FallbackInfo {
                        provider,
                        remaining_pct: remaining,
                    });
                }
            }
        }

        fallbacks.sort_by(|a, b| {
            b.remaining_pct
                .partial_cmp(&a.remaining_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.provider.cmp(&b.provider))
        });

        Ok(fallbacks)
    }

    pub fn insert_provider_event(&self, event: &ProviderEvent) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO provider_events (
                ts, provider, harness, session_id, model, model_class,
                input_tokens, output_tokens, thinking_tokens, latency_ms,
                exit_code, status_code, saturated, fallback_detected, error_kind
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            "#,
            params![
                event.ts,
                event.provider,
                event.harness,
                event.session_id,
                event.model,
                event.model_class,
                event.input_tokens,
                event.output_tokens,
                event.thinking_tokens,
                event.latency_ms,
                event.exit_code,
                event.status_code.map(i64::from),
                if event.saturated { 1i64 } else { 0i64 },
                event.fallback_detected,
                event.error_kind,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn sum_tokens_in_window(
        &self,
        provider: &str,
        model_class: Option<&str>,
        since_ts: i64,
    ) -> Result<(i64, i64)> {
        let conn = self.conn.lock().unwrap();
        let (tokens, count) = match model_class {
            Some(class) => conn.query_row(
                r#"
                SELECT
                    COALESCE(SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(thinking_tokens, 0)), 0),
                    COUNT(*)
                FROM provider_events
                WHERE provider = ?1 AND model_class = ?2 AND ts >= ?3
                "#,
                params![provider, class, since_ts],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?,
            None => conn.query_row(
                r#"
                SELECT
                    COALESCE(SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(thinking_tokens, 0)), 0),
                    COUNT(*)
                FROM provider_events
                WHERE provider = ?1 AND ts >= ?2
                "#,
                params![provider, since_ts],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?,
        };
        Ok((tokens, count))
    }

    pub fn get_calibration(
        &self,
        provider: &str,
        model_class: &str,
        window_name: &str,
    ) -> Result<Option<CalibrationModel>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            r#"
            SELECT
                provider, model_class, window_name, window_secs,
                estimated_cap_tokens, ewma_tokens_per_turn, ewma_alpha,
                last_saturation_ts, last_calibrated_at, samples
            FROM calibration_models
            WHERE provider = ?1 AND model_class = ?2 AND window_name = ?3
            "#,
            params![provider, model_class, window_name],
            |row| {
                Ok(CalibrationModel {
                    provider: row.get(0)?,
                    model_class: row.get(1)?,
                    window_name: row.get(2)?,
                    window_secs: row.get(3)?,
                    estimated_cap_tokens: row.get(4)?,
                    ewma_tokens_per_turn: row.get(5)?,
                    ewma_alpha: row.get(6)?,
                    last_saturation_ts: row.get(7)?,
                    last_calibrated_at: row.get(8)?,
                    samples: row.get(9)?,
                })
            },
        )
        .optional()
        .context("failed to query calibration model")
    }

    pub fn upsert_calibration(&self, cal: &CalibrationModel) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO calibration_models (
                provider, model_class, window_name, window_secs,
                estimated_cap_tokens, ewma_tokens_per_turn, ewma_alpha,
                last_saturation_ts, last_calibrated_at, samples
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(provider, model_class, window_name) DO UPDATE SET
                window_secs = excluded.window_secs,
                estimated_cap_tokens = excluded.estimated_cap_tokens,
                ewma_tokens_per_turn = excluded.ewma_tokens_per_turn,
                ewma_alpha = excluded.ewma_alpha,
                last_saturation_ts = excluded.last_saturation_ts,
                last_calibrated_at = excluded.last_calibrated_at,
                samples = excluded.samples
            "#,
            params![
                cal.provider,
                cal.model_class,
                cal.window_name,
                cal.window_secs,
                cal.estimated_cap_tokens,
                cal.ewma_tokens_per_turn,
                cal.ewma_alpha,
                cal.last_saturation_ts,
                cal.last_calibrated_at,
                cal.samples,
            ],
        )?;
        Ok(())
    }

    pub fn query_provider_events_today(&self) -> Result<Vec<ProviderEventSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT
                provider,
                harness,
                COUNT(*) as total_events,
                COALESCE(SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(thinking_tokens, 0)), 0) as total_tokens,
                SUM(CASE WHEN saturated != 0 THEN 1 ELSE 0 END) as saturated_count,
                CAST(COALESCE(AVG(latency_ms), 0) AS INTEGER) as avg_latency_ms
            FROM provider_events
            WHERE date(ts, 'unixepoch', 'localtime') = date('now', 'localtime')
            GROUP BY provider, harness
            ORDER BY total_events DESC, provider ASC
            "#,
        )?;

        let rows = stmt.query_map([], |row| {
            Ok(ProviderEventSummary {
                provider: row.get(0)?,
                harness: row.get(1)?,
                total_events: row.get(2)?,
                total_tokens: row.get(3)?,
                saturated_count: row.get(4)?,
                avg_latency_ms: row.get(5)?,
            })
        })?;

        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to query provider events summary")
    }

    pub fn upsert_anchor(&self, anchor: &QuotaAnchor) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO quota_anchors (
                provider, pct_remaining, reset_at, window_secs, anchored_at, drift_tokens
            ) VALUES (?1, ?2, ?3, ?4, ?5, 0)
            ON CONFLICT(provider) DO UPDATE SET
                pct_remaining = excluded.pct_remaining,
                reset_at = excluded.reset_at,
                window_secs = excluded.window_secs,
                anchored_at = excluded.anchored_at,
                drift_tokens = 0
            "#,
            params![
                anchor.provider,
                anchor.pct_remaining,
                anchor.reset_at,
                anchor.window_secs,
                anchor.anchored_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_anchor(&self, provider: &str) -> Result<Option<QuotaAnchor>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            r#"
            SELECT provider, pct_remaining, reset_at, window_secs, anchored_at, drift_tokens
            FROM quota_anchors
            WHERE provider = ?1
            "#,
            [provider],
            |row| {
                Ok(QuotaAnchor {
                    provider: row.get(0)?,
                    pct_remaining: row.get(1)?,
                    reset_at: row.get(2)?,
                    window_secs: row.get(3)?,
                    anchored_at: row.get(4)?,
                    drift_tokens: row.get(5)?,
                })
            },
        )
        .optional()
        .context("failed to query quota anchor")
    }

    pub fn list_anchors(&self) -> Result<Vec<QuotaAnchor>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT provider, pct_remaining, reset_at, window_secs, anchored_at, drift_tokens
            FROM quota_anchors
            ORDER BY provider ASC
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(QuotaAnchor {
                provider: row.get(0)?,
                pct_remaining: row.get(1)?,
                reset_at: row.get(2)?,
                window_secs: row.get(3)?,
                anchored_at: row.get(4)?,
                drift_tokens: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to list quota anchors")
    }

    pub fn add_anchor_drift(&self, provider: &str, tokens: i64, now: i64) -> Result<()> {
        if tokens <= 0 {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            UPDATE quota_anchors
            SET drift_tokens = drift_tokens + ?1
            WHERE provider = ?2 AND reset_at > ?3
            "#,
            params![tokens, provider, now],
        )?;
        Ok(())
    }

    pub fn insert_request(&self, log: &RequestLog) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO requests (
                key_name, key_prefix, client, model, endpoint,
                status_code, prompt_tokens, completion_tokens, total_tokens,
                quota_metric, retry_delay_seconds, error_message
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            "#,
            params![
                log.key_name,
                log.key_prefix,
                log.client,
                log.model,
                log.endpoint,
                log.status_code,
                log.prompt_tokens,
                log.completion_tokens,
                log.total_tokens,
                log.quota_metric,
                log.retry_delay_seconds,
                log.error_message,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn insert_error_log(&self, log: &ErrorLog) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO errors (
                request_id, key_name, client, model, endpoint,
                status_code, req_headers, resp_headers, req_metadata,
                resp_metadata, error_message
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            "#,
            params![
                log.request_id,
                log.key_name,
                log.client,
                log.model,
                log.endpoint,
                log.status_code,
                log.req_headers,
                log.resp_headers,
                log.req_metadata,
                log.resp_metadata,
                log.error_message,
            ],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn error_count_for_request(&self, request_id: i64) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM errors WHERE request_id = ?1",
            [request_id],
            |row| row.get(0),
        )
        .context("failed to count errors for request")
    }

    #[cfg(test)]
    pub fn total_error_count(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM errors", [], |row| row.get(0))
            .context("failed to count errors")
    }

    pub fn query_summary_today(&self) -> Result<Vec<KeyStats>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT
                key_name,
                COUNT(*) as total_requests,
                COALESCE(SUM(total_tokens), 0) as total_tokens,
                SUM(CASE WHEN status_code = 200 THEN 1 ELSE 0 END) as count_200,
                SUM(CASE WHEN status_code = 429 THEN 1 ELSE 0 END) as count_429,
                SUM(CASE WHEN status_code != 200 AND status_code != 429 THEN 1 ELSE 0 END) as count_other,
                MAX(CASE WHEN status_code = 429 THEN timestamp ELSE NULL END) as last_429_time
            FROM requests
            WHERE date(timestamp, 'localtime') = date('now', 'localtime')
            GROUP BY key_name
            ORDER BY key_name ASC
            "#,
        )?;

        let rows = stmt.query_map([], |row| {
            let key_name: String = row.get(0)?;
            let total_requests: i64 = row.get(1)?;
            let total_tokens: i64 = row.get(2)?;
            let count_200: i64 = row.get(3)?;
            let count_429: i64 = row.get(4)?;
            let count_other: i64 = row.get(5)?;
            let last_429_time: Option<String> = row.get(6)?;

            Ok((
                key_name,
                total_requests,
                total_tokens,
                count_200,
                count_429,
                count_other,
                last_429_time,
            ))
        })?;

        let mut stats = Vec::new();
        for item in rows {
            let (
                key_name,
                total_requests,
                total_tokens,
                count_200,
                count_429,
                count_other,
                last_429_time,
            ) = item?;

            let mut last_quota_metric = None;
            let mut last_retry_delay = None;

            if count_429 > 0 {
                let mut detail_stmt = conn.prepare(
                    r#"
                    SELECT quota_metric, retry_delay_seconds
                    FROM requests
                    WHERE key_name = ?1 AND status_code = 429
                    ORDER BY id DESC LIMIT 1
                    "#,
                )?;
                let mut detail_rows = detail_stmt.query([&key_name])?;
                if let Some(detail_row) = detail_rows.next()? {
                    last_quota_metric = detail_row.get(0)?;
                    last_retry_delay = detail_row.get(1)?;
                }
            }

            stats.push(KeyStats {
                key_name,
                total_requests,
                total_tokens,
                count_200,
                count_429,
                count_other,
                last_429_time,
                last_quota_metric,
                last_retry_delay,
            });
        }

        Ok(stats)
    }

    pub fn query_client_summary_today(&self) -> Result<Vec<ClientStats>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT
                client,
                COUNT(*) as total_requests,
                COALESCE(SUM(total_tokens), 0) as total_tokens,
                SUM(CASE WHEN status_code = 200 THEN 1 ELSE 0 END) as count_200,
                SUM(CASE WHEN status_code = 429 THEN 1 ELSE 0 END) as count_429,
                SUM(CASE WHEN status_code != 200 AND status_code != 429 THEN 1 ELSE 0 END) as count_other
            FROM requests
            WHERE date(timestamp, 'localtime') = date('now', 'localtime')
            GROUP BY client
            ORDER BY total_requests DESC, client ASC
            "#,
        )?;

        let rows = stmt.query_map([], |row| {
            let client: String = row.get(0)?;
            let total_requests: i64 = row.get(1)?;
            let total_tokens: i64 = row.get(2)?;
            let count_200: i64 = row.get(3)?;
            let count_429: i64 = row.get(4)?;
            let count_other: i64 = row.get(5)?;

            Ok(ClientStats {
                client,
                total_requests,
                total_tokens,
                count_200,
                count_429,
                count_other,
            })
        })?;

        let mut stats = Vec::new();
        for item in rows {
            stats.push(item?);
        }

        Ok(stats)
    }

    pub fn query_model_summary_today(&self) -> Result<Vec<ModelStats>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT
                CASE
                    WHEN model IS NULL OR model = '' THEN 'unknown'
                    WHEN model LIKE 'models/%' THEN SUBSTR(model, 8)
                    ELSE model
                END as normalized_model,
                COUNT(*) as total_requests,
                COALESCE(SUM(total_tokens), 0) as total_tokens,
                SUM(CASE WHEN status_code = 200 THEN 1 ELSE 0 END) as count_200,
                SUM(CASE WHEN status_code = 429 THEN 1 ELSE 0 END) as count_429,
                SUM(CASE WHEN status_code != 200 AND status_code != 429 THEN 1 ELSE 0 END) as count_other
            FROM requests
            WHERE date(timestamp, 'localtime') = date('now', 'localtime')
            GROUP BY normalized_model
            ORDER BY total_requests DESC, normalized_model ASC
            "#,
        )?;

        let rows = stmt.query_map([], |row| {
            let model: String = row.get(0)?;
            let total_requests: i64 = row.get(1)?;
            let total_tokens: i64 = row.get(2)?;
            let count_200: i64 = row.get(3)?;
            let count_429: i64 = row.get(4)?;
            let count_other: i64 = row.get(5)?;

            Ok(ModelStats {
                model,
                total_requests,
                total_tokens,
                count_200,
                count_429,
                count_other,
            })
        })?;

        let mut stats = Vec::new();
        for item in rows {
            stats.push(item?);
        }

        Ok(stats)
    }
}

fn is_compact_date_only_bucket(bucket: &str) -> bool {
    matches!(bucket, "w" | "7d" | "m" | "gw" | "3pw" | "weekly")
}

fn load_snapshot_at(
    conn: &Connection,
    provider: &str,
    fetched_at: i64,
) -> Result<Option<ProviderSnapshot>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT account, bucket, remaining_pct, used_raw, max_raw, unit, status, resets_at, source
        FROM quota_snapshots
        WHERE provider = ?1 AND fetched_at = ?2
        ORDER BY id ASC
        "#,
    )?;

    let mut account = String::new();
    let mut source = SnapshotSource::Api;
    let mut windows = Vec::new();

    let rows = stmt.query_map(params![provider, fetched_at], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
            row.get::<_, Option<f64>>(3)?,
            row.get::<_, Option<f64>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, String>(8)?,
        ))
    })?;

    for row in rows {
        let (acct, bucket, remaining_pct, used_raw, max_raw, unit, status_str, resets_at, src_str) =
            row?;
        account = acct;
        source = SnapshotSource::parse(&src_str);
        let compact_date_only = is_compact_date_only_bucket(&bucket);
        windows.push(QuotaWindow {
            name: bucket,
            remaining_pct,
            used_raw,
            max_raw,
            unit,
            status: WindowStatus::parse(&status_str),
            resets_at,
            compact_date_only,
        });
    }

    if windows.is_empty() {
        return Ok(None);
    }

    Ok(Some(ProviderSnapshot {
        provider: provider.to_string(),
        account,
        windows,
        account_status: None,
        source,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db_path(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("brainjuice_db_test_{name}_{ts}.db"))
    }

    fn sample_snapshot(provider: &str, account: &str, pct_5h: f64, pct_w: f64) -> ProviderSnapshot {
        ProviderSnapshot {
            provider: provider.to_string(),
            account: account.to_string(),
            windows: vec![
                QuotaWindow {
                    name: "5h".to_string(),
                    remaining_pct: pct_5h,
                    used_raw: None,
                    max_raw: None,
                    unit: None,
                    status: if pct_5h <= 0.0 {
                        WindowStatus::RateLimited
                    } else {
                        WindowStatus::Ok
                    },
                    resets_at: Some("2026-12-09T00:00:00Z".to_string()),
                    compact_date_only: false,
                },
                QuotaWindow {
                    name: "w".to_string(),
                    remaining_pct: pct_w,
                    used_raw: None,
                    max_raw: None,
                    unit: None,
                    status: WindowStatus::Ok,
                    resets_at: Some("2026-12-14T00:00:00Z".to_string()),
                    compact_date_only: true,
                },
            ],
            account_status: None,
            source: SnapshotSource::Api,
        }
    }

    #[test]
    fn test_insert_and_query_summary() {
        let db = Db::open_in_memory().unwrap();

        db.insert_request(&RequestLog {
            key_name: "A".to_string(),
            key_prefix: "AIza...A".to_string(),
            client: "hermes".to_string(),
            model: Some("gemini-2.5-flash".to_string()),
            endpoint: "/v1beta/models/...".to_string(),
            status_code: 200,
            prompt_tokens: Some(100),
            completion_tokens: Some(50),
            total_tokens: Some(150),
            quota_metric: None,
            retry_delay_seconds: None,
            error_message: None,
        })
        .unwrap();

        db.insert_request(&RequestLog {
            key_name: "A".to_string(),
            key_prefix: "AIza...A".to_string(),
            client: "hermes".to_string(),
            model: Some("gemini-2.5-flash".to_string()),
            endpoint: "/v1beta/models/...".to_string(),
            status_code: 429,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            quota_metric: Some("QueriesPerMinute".to_string()),
            retry_delay_seconds: Some(58.0),
            error_message: Some("Resource exhausted".to_string()),
        })
        .unwrap();

        let summary = db.query_summary_today().unwrap();
        assert_eq!(summary.len(), 1);
        let s = &summary[0];
        assert_eq!(s.key_name, "A");
        assert_eq!(s.total_requests, 2);
        assert_eq!(s.total_tokens, 150);
        assert_eq!(s.count_200, 1);
        assert_eq!(s.count_429, 1);
        assert_eq!(s.last_quota_metric.as_deref(), Some("QueriesPerMinute"));
        assert_eq!(s.last_retry_delay, Some(58.0));

        let client_summary = db.query_client_summary_today().unwrap();
        assert_eq!(client_summary.len(), 1);
        assert_eq!(client_summary[0].client, "hermes");

        let model_summary = db.query_model_summary_today().unwrap();
        assert_eq!(model_summary.len(), 1);
        assert_eq!(model_summary[0].model, "gemini-2.5-flash");
    }

    #[test]
    fn test_file_db_uses_wal_and_migrates_v0_preserving_requests() {
        let path = temp_db_path("migrate_v0");

        // Create a legacy v0 DB with pre-existing requests row
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE requests (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                    key_name TEXT NOT NULL,
                    key_prefix TEXT NOT NULL,
                    client TEXT NOT NULL,
                    model TEXT,
                    endpoint TEXT NOT NULL,
                    status_code INTEGER NOT NULL,
                    prompt_tokens INTEGER,
                    completion_tokens INTEGER,
                    total_tokens INTEGER,
                    quota_metric TEXT,
                    retry_delay_seconds REAL,
                    error_message TEXT
                );
                INSERT INTO requests (key_name, key_prefix, client, endpoint, status_code, total_tokens)
                VALUES ('A', 'AIza...A', 'codewhale', '/v1', 200, 42);
                "#,
            )
            .unwrap();
        }

        let db = Db::open_path(&path).unwrap();
        assert_eq!(db.journal_mode().unwrap().to_lowercase(), "wal");
        assert_eq!(db.user_version().unwrap(), 2);

        let summary = db.query_summary_today().unwrap();
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].total_tokens, 42);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn test_sessions_upsert_and_ttl_pruning() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_session(
            &SessionRecord {
                session_id: "old".into(),
                harness: "codewhale".into(),
                provider: "zenmux".into(),
                model: Some("m1".into()),
                workspace: None,
                updated_at: 100,
            },
            60,
        )
        .unwrap();

        db.upsert_session(
            &SessionRecord {
                session_id: "fresh".into(),
                harness: "codewhale".into(),
                provider: "opencode_go".into(),
                model: Some("m2".into()),
                workspace: Some("/w".into()),
                updated_at: 200,
            },
            60,
        )
        .unwrap();

        assert!(db.get_session("old").unwrap().is_none());
        let fresh = db.get_session("fresh").unwrap().unwrap();
        assert_eq!(fresh.provider, "opencode_go");
        assert_eq!(fresh.workspace.as_deref(), Some("/w"));
    }

    #[test]
    fn test_snapshot_cache_ttl_and_fallbacks() {
        let db = Db::open_in_memory().unwrap();
        let oc = sample_snapshot("opencode", "main", 80.0, 33.0);
        let zm = sample_snapshot("zenmux", "starter", 62.0, 75.0);
        let limited = sample_snapshot("limited", "X", 0.0, 50.0);

        db.record_snapshot(&oc, 1000).unwrap();
        db.record_snapshot(&zm, 1010).unwrap();
        db.record_snapshot(&limited, 1015).unwrap();

        let hit = db.latest_snapshot("opencode", 60, 1050).unwrap().unwrap();
        assert_eq!(hit.binding_remaining_pct(), 33.0);
        assert!(db.latest_snapshot("opencode", 60, 1100).unwrap().is_none());

        let fallbacks = db.latest_fallbacks("opencode", 300, 1050).unwrap();
        assert_eq!(fallbacks.len(), 1);
        assert_eq!(fallbacks[0].provider, "zenmux");
        assert_eq!(fallbacks[0].remaining_pct, 62.0);
    }

    #[test]
    fn test_provider_events_window_and_calibration_upsert() {
        let db = Db::open_in_memory().unwrap();
        db.insert_provider_event(&ProviderEvent {
            ts: 100,
            provider: "agy".into(),
            harness: "agy".into(),
            session_id: Some("s1".into()),
            model: Some("gemini-4-neon-high".into()),
            model_class: Some("pro".into()),
            input_tokens: Some(1000),
            output_tokens: Some(500),
            thinking_tokens: Some(250),
            latency_ms: Some(1200),
            exit_code: Some(0),
            status_code: Some(200),
            saturated: false,
            fallback_detected: None,
            error_kind: None,
        })
        .unwrap();

        db.insert_provider_event(&ProviderEvent {
            ts: 500,
            provider: "agy".into(),
            harness: "agy-wrapper".into(),
            session_id: Some("s1".into()),
            model: Some("gemini-4-neon-high".into()),
            model_class: Some("pro".into()),
            input_tokens: Some(2000),
            output_tokens: Some(1000),
            thinking_tokens: None,
            latency_ms: Some(2400),
            exit_code: Some(1),
            status_code: Some(429),
            saturated: true,
            fallback_detected: None,
            error_kind: Some("RESOURCE_EXHAUSTED".into()),
        })
        .unwrap();

        let (tokens, count) = db.sum_tokens_in_window("agy", Some("pro"), 200).unwrap();
        assert_eq!(tokens, 3000);
        assert_eq!(count, 1);

        let (all_tokens, all_count) = db.sum_tokens_in_window("agy", None, 0).unwrap();
        assert_eq!(all_tokens, 4750);
        assert_eq!(all_count, 2);

        let cal = CalibrationModel {
            provider: "agy".into(),
            model_class: "pro".into(),
            window_name: "5h".into(),
            window_secs: 18_000,
            estimated_cap_tokens: 1_500_000.0,
            ewma_tokens_per_turn: 2500.0,
            ewma_alpha: 0.3,
            last_saturation_ts: Some(500),
            last_calibrated_at: 500,
            samples: 2,
        };
        db.upsert_calibration(&cal).unwrap();
        let loaded = db.get_calibration("agy", "pro", "5h").unwrap().unwrap();
        assert_eq!(loaded, cal);
    }

    #[test]
    fn test_concurrent_wal_writes() {
        let path = temp_db_path("concurrent_wal");
        let db = Arc::new(Db::open_path(&path).unwrap());

        let mut handles = Vec::new();
        for t in 0..4 {
            let db_ref = Arc::clone(&db);
            handles.push(std::thread::spawn(move || {
                for i in 0..15 {
                    db_ref
                        .insert_provider_event(&ProviderEvent {
                            ts: 1_700_000_000 + t * 100 + i,
                            provider: "agy".into(),
                            harness: "agy".into(),
                            session_id: None,
                            model: None,
                            model_class: Some("flash".into()),
                            input_tokens: Some(10),
                            output_tokens: Some(5),
                            thinking_tokens: None,
                            latency_ms: Some(10),
                            exit_code: Some(0),
                            status_code: Some(200),
                            saturated: false,
                            fallback_detected: None,
                            error_kind: None,
                        })
                        .unwrap();
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let (tokens, count) = db.sum_tokens_in_window("agy", Some("flash"), 0).unwrap();
        assert_eq!(count, 60);
        assert_eq!(tokens, 900);

        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn test_quota_anchors_upsert_drift_and_reset() {
        let db = Db::open_in_memory().unwrap();
        let anchor = QuotaAnchor {
            provider: "agy".into(),
            pct_remaining: 0.50,
            reset_at: 2_000,
            window_secs: 604_800,
            anchored_at: 1_000,
            drift_tokens: 999,
        };
        db.upsert_anchor(&anchor).unwrap();

        let loaded = db.get_anchor("agy").unwrap().unwrap();
        assert_eq!(loaded.drift_tokens, 0);
        assert_eq!(loaded.pct_remaining, 0.50);

        // Drift accumulates while reset_at > now
        db.add_anchor_drift("agy", 1_500, 1_200).unwrap();
        db.add_anchor_drift("agy", 500, 1_300).unwrap();
        // Expired reset_at does not accumulate drift
        db.add_anchor_drift("agy", 10_000, 2_500).unwrap();
        assert_eq!(db.get_anchor("agy").unwrap().unwrap().drift_tokens, 2_000);

        // Re-sync resets drift_tokens back to 0
        db.upsert_anchor(&QuotaAnchor {
            pct_remaining: 0.45,
            anchored_at: 1_400,
            ..anchor
        })
        .unwrap();
        let resynced = db.get_anchor("agy").unwrap().unwrap();
        assert_eq!(resynced.drift_tokens, 0);
        assert_eq!(resynced.pct_remaining, 0.45);
        assert_eq!(db.list_anchors().unwrap().len(), 1);
    }
}
