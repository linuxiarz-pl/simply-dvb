//! Data layer (SQLite via sqlx).

use crate::dvb::scan::{FoundMux, FoundService};
use crate::dvb::{DeliverySystem, TuneParams};
use crate::ts::tables::PmtStream;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{AssertSqlSafe, ConnectOptions, FromRow, SqlitePool};
use std::path::Path;
use std::str::FromStr;

pub fn medium_of(p: &TuneParams) -> &'static str {
    if p.delsys.is_cable() {
        "cable"
    } else {
        "terrestrial"
    }
}

pub fn now() -> i64 {
    crate::clock::now()
}

#[derive(Clone)]
pub struct Db {
    pub pool: SqlitePool,
}

/// Reports committed database changes: `PRAGMA data_version` on a separate connection
/// changes whenever another connection commits, whatever was written. Lets consumers
/// (HTSP async metadata) sleep while nothing changes instead of re-reading on a timer.
pub async fn watch_changes(db: Db, tx: tokio::sync::watch::Sender<u64>) {
    use sqlx::Connection;
    let opts = db.pool.connect_options();
    loop {
        let mut conn = match opts.connect().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("database change watch: {e:#}");
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                continue;
            }
        };
        let mut last: Option<i64> = None;
        loop {
            // In WAL mode the connection only notices other commits when it starts a
            // read, so read something tiny first.
            let probe = async {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_schema WHERE 0")
                    .fetch_one(&mut conn)
                    .await?;
                sqlx::query_scalar::<_, i64>("PRAGMA data_version")
                    .fetch_one(&mut conn)
                    .await
            };
            match probe.await {
                Ok(v) => {
                    if last.is_some_and(|l| l != v) {
                        tracing::debug!("database changed (data_version {v})");
                        tx.send_modify(|n| *n += 1);
                    }
                    last = Some(v);
                }
                Err(_) => {
                    // reconnect; report a change to be safe
                    tx.send_modify(|n| *n += 1);
                    let _ = conn.close().await;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
}

/// Bumped whenever programme data changes, so EPG consumers (HTSP clients) only rebuild
/// their view when there is something new.
static EPG_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn epg_version() -> u64 {
    EPG_VERSION.load(std::sync::atomic::Ordering::Relaxed)
}

fn epg_changed() {
    EPG_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct User {
    pub id: i64,
    pub username: String,
    #[serde(skip_serializing)]
    pub password_hash: String,
    pub role: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Mux {
    pub id: i64,
    pub delsys: String,
    pub medium: String,
    pub frequency_hz: i64,
    pub bandwidth_hz: i64,
    pub plp_id: Option<i64>,
    pub symbol_rate: Option<i64>,
    pub modulation: Option<String>,
    pub onid: Option<i64>,
    pub ts_id: Option<i64>,
    pub network_name: String,
    pub enabled: bool,
    pub last_scan: Option<i64>,
    pub last_epg: Option<i64>,
}

impl Mux {
    pub fn params(&self) -> TuneParams {
        TuneParams {
            delsys: DeliverySystem::parse(&self.delsys).unwrap_or(DeliverySystem::Dvbt2),
            frequency_hz: self.frequency_hz as u64,
            bandwidth_hz: self.bandwidth_hz as u32,
            plp_id: self.plp_id.map(|p| p as u32),
            symbol_rate: self.symbol_rate.map(|s| s as u32),
            modulation: self.modulation.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Service {
    pub id: i64,
    pub mux_id: i64,
    pub sid: i64,
    pub name: String,
    pub provider: String,
    pub service_type: i64,
    pub kind: String,
    pub lcn: Option<i64>,
    pub pmt_pid: i64,
    pub pcr_pid: i64,
    pub streams: String,
    pub scrambled: bool,
    pub last_seen: i64,
}

impl Service {
    pub fn streams(&self) -> Vec<PmtStream> {
        serde_json::from_str(&self.streams).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Channel {
    pub id: i64,
    pub number: i64,
    pub name: String,
    pub service_id: Option<i64>,
    pub enabled: bool,
    pub grp: String,
    pub icon: String,
    pub epg_id: String,
    pub share_token: Option<String>,
    pub share_enabled: bool,
    pub created_at: i64,
}

impl Channel {
    /// Stable tvheadend-style identifier (32 hex chars), used in M3U/XMLTV.
    pub fn uuid(&self) -> String {
        use sha2::Digest;
        // The seed keeps the project's original name on purpose: changing it would change every
        // channel UUID and break playlists/EPG mappings already configured in clients.
        let d = sha2::Sha256::digest(format!("simple-dvbt/channel/{}", self.id).as_bytes());
        d.iter().take(16).map(|b| format!("{b:02x}")).collect()
    }

    /// Channel id in XMLTV / tvg-id (UUID by default, like tvheadend).
    pub fn xmltv_id(&self) -> String {
        if self.epg_id.is_empty() {
            self.uuid()
        } else {
            self.epg_id.clone()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct EpgEvent {
    pub id: i64,
    pub channel_id: i64,
    pub start: i64,
    pub stop: i64,
    pub title: String,
    pub summary: String,
    pub description: String,
    pub genre: String,
    pub rating: Option<i64>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Recording {
    pub id: i64,
    pub channel_id: Option<i64>,
    pub channel_name: String,
    pub title: String,
    pub description: String,
    pub start: i64,
    pub stop: i64,
    pub pre_padding: i64,
    pub post_padding: i64,
    pub status: String,
    pub error: String,
    pub file: String,
    pub size: i64,
    pub duration: f64,
    pub created_at: i64,
    pub autorec_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct AutoRec {
    pub id: i64,
    pub name: String,
    pub pattern: String,
    pub channel_id: Option<i64>,
    pub enabled: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct AccessToken {
    pub id: i64,
    pub name: String,
    pub token: String,
    pub allow_cidrs: String,
    pub enabled: bool,
    pub created_at: i64,
    pub last_used: Option<i64>,
    /// Address the token was last used from.
    #[sqlx(default)]
    #[serde(default)]
    pub last_ip: Option<String>,
    /// Login of the client account (tvheadend-style user name; the password is `token`).
    #[sqlx(default)]
    #[serde(default)]
    pub username: Option<String>,
    /// May schedule and cancel recordings (HTSP, tvheadend API).
    #[sqlx(default)]
    #[serde(default = "default_true")]
    pub can_record: bool,
    /// "token" (the token alone opens access) or "user" (login and password, both required).
    #[sqlx(default)]
    #[serde(default = "default_kind")]
    pub kind: String,
}

fn default_kind() -> String {
    "token".into()
}

impl AccessToken {
    pub fn is_user(&self) -> bool {
        self.kind == "user"
    }
}

fn default_true() -> bool {
    true
}

/// A login made from a display name: lower case, letters/digits and `-`, Polish letters
/// spelled without accents ("Salon Sony TV" → "salon-sony-tv").
pub fn login_from_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.trim().to_lowercase().chars() {
        let c = match ch {
            'ą' => 'a',
            'ć' => 'c',
            'ę' => 'e',
            'ł' => 'l',
            'ń' => 'n',
            'ó' => 'o',
            'ś' => 's',
            'ź' | 'ż' => 'z',
            'ä' => 'a',
            'ö' => 'o',
            'ü' => 'u',
            'é' | 'è' => 'e',
            'á' | 'à' => 'a',
            c if c.is_ascii_alphanumeric() => c,
            _ => '-',
        };
        if c == '-' && (out.is_empty() || out.ends_with('-')) {
            continue;
        }
        out.push(c);
    }
    let out = out
        .trim_end_matches('-')
        .chars()
        .take(32)
        .collect::<String>();
    if out.is_empty() {
        "client".into()
    } else {
        out
    }
}

/// Is this a usable login? (what `login_from_name` produces, plus `.` and `_`)
pub fn valid_login(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
}

/// A panel session (signed-in browser).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SessionInfo {
    pub token_hash: String,
    pub user_id: i64,
    pub username: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub last_seen: i64,
    pub ip: String,
    pub user_agent: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StatusCounts {
    pub services: i64,
    pub recordings: i64,
    pub scheduled: i64,
    pub recording: i64,
}

/// A finished viewing session.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WatchRecord {
    pub channel_id: Option<i64>,
    pub channel_name: String,
    pub kind: String,
    pub who: String,
    pub ip: String,
    pub device: String,
    pub started: i64,
    pub ended: i64,
    pub bytes: i64,
}

/// New EPG event to store.
#[derive(Debug, Clone)]
pub struct NewEpg {
    pub channel_id: i64,
    pub start: i64,
    pub stop: i64,
    pub title: String,
    pub summary: String,
    pub description: String,
    pub genre: String,
    pub rating: Option<i64>,
    /// Over-the-air only: strength of the EIT table the event came from
    /// (see [`eit_rank`]); ignored for XMLTV.
    pub rank: i64,
}

/// Where a programme comes from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EpgSource {
    /// EIT of a multiplex
    Ota,
    Xmltv,
}

impl EpgSource {
    fn as_str(self) -> &'static str {
        match self {
            EpgSource::Ota => "ota",
            EpgSource::Xmltv => "xmltv",
        }
    }
}

/// Strength of an EIT table: own schedule > other mux's schedule > own p/f > other p/f.
pub fn eit_rank(table_id: u8) -> i64 {
    match table_id {
        0x50..=0x5F => 3,
        0x60..=0x6F => 2,
        0x4E => 1,
        _ => 0,
    }
}

/// `a` and `b` (start, stop) overlap by more than half of the shorter one – a real schedule
/// change, not neighbours whose edges touch or overlap by a minute or two (cable headends
/// that re-generate the EIT often round durations up, so each programme runs a little into
/// the next one).
pub fn overlaps_much(a: (i64, i64), b: (i64, i64)) -> bool {
    let ov = a.1.min(b.1) - a.0.max(b.0);
    ov > 0 && ov * 2 > (a.1 - a.0).min(b.1 - b.0).max(1)
}

impl Db {
    pub async fn open(path: &Path) -> Result<Self> {
        let opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(10))
            // diagnostics: statements that keep the database busy show up in the log
            .log_statements(log::LevelFilter::Trace)
            .log_slow_statements(
                log::LevelFilter::Warn,
                std::time::Duration::from_millis(250),
            );
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await
            .context("opening the SQLite database")?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .context("database migrations")?;
        Ok(Db { pool })
    }

    pub async fn memory() -> Result<Self> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Db { pool })
    }

    // ------------------------------------------------------------ maintenance (CLI)

    /// Closes the pool (checkpoints the WAL).
    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// Consistent copy of the database (safe while the server is running).
    pub async fn backup_to(&self, path: &std::path::Path) -> Result<()> {
        sqlx::query("VACUUM INTO ?")
            .bind(path.to_string_lossy().to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// `PRAGMA integrity_check` – "ok" or the list of problems.
    pub async fn integrity_check(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn vacuum(&self) -> Result<()> {
        sqlx::query("VACUUM").execute(&self.pool).await?;
        Ok(())
    }

    /// Signs a user out everywhere.
    pub async fn delete_user_sessions(&self, user_id: i64) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM sessions WHERE user_id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    /// Counts for the overview page, without loading the tables.
    pub async fn status_counts(&self) -> Result<StatusCounts> {
        Ok(sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM services) AS services,
                    COUNT(*) AS recordings,
                    COALESCE(SUM(status = 'scheduled'), 0) AS scheduled,
                    COALESCE(SUM(status = 'recording'), 0) AS recording
             FROM recordings",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Row counts of the main tables (for `simply-dvb status`).
    pub async fn table_counts(&self) -> Result<Vec<(&'static str, i64)>> {
        let mut out = Vec::new();
        for t in [
            "muxes",
            "services",
            "channels",
            "epg_events",
            "recordings",
            "autorec",
            "users",
            "access_tokens",
        ] {
            let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT COUNT(*) FROM {t}")))
                .fetch_one(&self.pool)
                .await
                .unwrap_or(-1);
            out.push((t, n));
        }
        Ok(out)
    }

    // ------------------------------------------------------------ settings

    pub async fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query("INSERT INTO settings(key, value) VALUES(?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------ users

    pub async fn users(&self) -> Result<Vec<User>> {
        Ok(sqlx::query_as("SELECT * FROM users ORDER BY username")
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn user_count(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn user_by_name(&self, name: &str) -> Result<Option<User>> {
        Ok(sqlx::query_as("SELECT * FROM users WHERE username = ?")
            .bind(name)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn user(&self, id: i64) -> Result<Option<User>> {
        Ok(sqlx::query_as("SELECT * FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn create_user(&self, name: &str, hash: &str, role: &str) -> Result<i64> {
        let r = sqlx::query(
            "INSERT INTO users(username, password_hash, role, created_at) VALUES(?, ?, ?, ?)",
        )
        .bind(name)
        .bind(hash)
        .bind(role)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(r.last_insert_rowid())
    }

    pub async fn update_user(&self, id: i64, hash: Option<&str>, role: Option<&str>) -> Result<()> {
        if let Some(h) = hash {
            sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
                .bind(h)
                .bind(id)
                .execute(&self.pool)
                .await?;
            sqlx::query("DELETE FROM sessions WHERE user_id = ?")
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        if let Some(r) = role {
            sqlx::query("UPDATE users SET role = ? WHERE id = ?")
                .bind(r)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn delete_user(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------ sessions

    pub async fn create_session(
        &self,
        token_hash: &str,
        user_id: i64,
        ttl: i64,
        ip: &str,
        user_agent: &str,
    ) -> Result<()> {
        let n = now();
        sqlx::query("INSERT INTO sessions(token_hash, user_id, created_at, expires_at, ip, user_agent, last_seen) VALUES(?, ?, ?, ?, ?, ?, ?)")
            .bind(token_hash)
            .bind(user_id)
            .bind(n)
            .bind(n + ttl)
            .bind(ip)
            .bind(user_agent.chars().take(300).collect::<String>())
            .bind(n)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM sessions WHERE expires_at < ?")
            .bind(n)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn session_user(&self, token_hash: &str) -> Result<Option<User>> {
        let n = now();
        #[derive(FromRow)]
        struct Row {
            #[sqlx(flatten)]
            user: User,
            session_seen: i64,
        }
        let r: Option<Row> = sqlx::query_as(
            "SELECT u.*, s.last_seen AS session_seen FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ? AND s.expires_at > ?",
        )
        .bind(token_hash)
        .bind(n)
        .fetch_optional(&self.pool)
        .await?;
        if r.as_ref().is_some_and(|r| r.session_seen < n - 60) {
            // "last active" for the device list – at most one write a minute per session.
            // Checked first: even an UPDATE that changes nothing waits for the write lock.
            sqlx::query("UPDATE sessions SET last_seen = ? WHERE token_hash = ? AND last_seen < ?")
                .bind(n)
                .bind(token_hash)
                .bind(n - 60)
                .execute(&self.pool)
                .await?;
        }
        Ok(r.map(|r| r.user))
    }

    /// Panel sessions (of one user, or of everybody).
    pub async fn sessions(&self, user_id: Option<i64>) -> Result<Vec<SessionInfo>> {
        Ok(sqlx::query_as(
            "SELECT s.token_hash, s.user_id, u.username, s.created_at, s.expires_at, s.last_seen, s.ip, s.user_agent
             FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.expires_at > ? AND (? IS NULL OR s.user_id = ?)
             ORDER BY s.last_seen DESC",
        )
        .bind(now())
        .bind(user_id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Ends sessions whose hash starts with `prefix` (optionally only one user's).
    pub async fn delete_session_prefix(&self, prefix: &str, user_id: Option<i64>) -> Result<u64> {
        if prefix.len() < 12 || !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(0);
        }
        Ok(sqlx::query(
            "DELETE FROM sessions WHERE substr(token_hash, 1, ?) = ? AND (? IS NULL OR user_id = ?)",
        )
        .bind(prefix.len() as i64)
        .bind(prefix)
        .bind(user_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// Ends all sessions of a user except the given one.
    pub async fn delete_other_sessions(&self, user_id: i64, keep_hash: &str) -> Result<u64> {
        Ok(
            sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token_hash <> ?")
                .bind(user_id)
                .bind(keep_hash)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }

    // ------------------------------------------------------------ watch history

    pub async fn add_watch(&self, w: &WatchRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO watch_history(channel_id, channel_name, kind, who, ip, device, started, ended, bytes)
             VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(w.channel_id)
        .bind(&w.channel_name)
        .bind(&w.kind)
        .bind(&w.who)
        .bind(&w.ip)
        .bind(&w.device)
        .bind(w.started)
        .bind(w.ended)
        .bind(w.bytes)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Viewing sessions that overlap [from, to).
    pub async fn watch_history(&self, from: i64, to: i64) -> Result<Vec<WatchRecord>> {
        Ok(sqlx::query_as(
            "SELECT channel_id, channel_name, kind, who, ip, device, started, ended, bytes
             FROM watch_history WHERE ended > ? AND started < ? ORDER BY started",
        )
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn prune_watch_history(&self, before: i64) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM watch_history WHERE ended < ?")
            .bind(before)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    pub async fn clear_watch_history(&self) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM watch_history")
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    pub async fn delete_session(&self, token_hash: &str) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------ adapters

    pub async fn adapter_config(&self, id: &str) -> Result<(bool, i64)> {
        let r: Option<(bool, i64)> =
            sqlx::query_as("SELECT enabled, priority FROM adapters WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(r.unwrap_or((true, 0)))
    }

    pub async fn set_adapter_config(&self, id: &str, enabled: bool, priority: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO adapters(id, enabled, priority) VALUES(?, ?, ?) ON CONFLICT(id) DO UPDATE SET enabled = excluded.enabled, priority = excluded.priority",
        )
        .bind(id)
        .bind(enabled)
        .bind(priority)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ------------------------------------------------------------ muxes & services

    pub async fn muxes(&self) -> Result<Vec<Mux>> {
        Ok(sqlx::query_as("SELECT * FROM muxes ORDER BY frequency_hz")
            .fetch_all(&self.pool)
            .await?)
    }

    /// Muxes whose EPG can be used by at least one enabled channel.
    pub async fn epg_muxes(&self) -> Result<Vec<Mux>> {
        Ok(sqlx::query_as(
            "SELECT m.* FROM muxes m WHERE m.enabled = 1 AND EXISTS (
                SELECT 1 FROM services s JOIN channels c ON c.service_id = s.id
                WHERE s.mux_id = m.id AND c.enabled = 1
            ) ORDER BY m.last_epg ASC, m.frequency_hz ASC",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn mux(&self, id: i64) -> Result<Option<Mux>> {
        Ok(sqlx::query_as("SELECT * FROM muxes WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn upsert_mux(&self, p: &TuneParams) -> Result<i64> {
        let medium = medium_of(p);
        sqlx::query(
            "INSERT INTO muxes(delsys, medium, frequency_hz, bandwidth_hz, plp_id, symbol_rate, modulation) VALUES(?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(medium, frequency_hz) DO UPDATE SET delsys = excluded.delsys, bandwidth_hz = excluded.bandwidth_hz,
               plp_id = excluded.plp_id, symbol_rate = excluded.symbol_rate, modulation = excluded.modulation",
        )
        .bind(p.delsys.as_str())
        .bind(medium)
        .bind(p.frequency_hz as i64)
        .bind(p.bandwidth_hz as i64)
        .bind(p.plp_id.map(|x| x as i64))
        .bind(p.symbol_rate.map(|x| x as i64))
        .bind(&p.modulation)
        .execute(&self.pool)
        .await?;
        Ok(
            sqlx::query_scalar("SELECT id FROM muxes WHERE medium = ? AND frequency_hz = ?")
                .bind(medium)
                .bind(p.frequency_hz as i64)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Whether a mux with this frequency (in the given medium) is already in the database.
    pub async fn mux_exists(&self, p: &TuneParams) -> Result<bool> {
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM muxes WHERE medium = ? AND frequency_hz = ?")
                .bind(medium_of(p))
                .bind(p.frequency_hz as i64)
                .fetch_one(&self.pool)
                .await?;
        Ok(n > 0)
    }

    pub async fn update_mux(&self, id: i64, p: &TuneParams, enabled: bool) -> Result<()> {
        sqlx::query(
            "UPDATE muxes SET delsys = ?, medium = ?, frequency_hz = ?, bandwidth_hz = ?, plp_id = ?, symbol_rate = ?, modulation = ?, enabled = ? WHERE id = ?",
        )
        .bind(p.delsys.as_str())
        .bind(medium_of(p))
        .bind(p.frequency_hz as i64)
        .bind(p.bandwidth_hz as i64)
        .bind(p.plp_id.map(|x| x as i64))
        .bind(p.symbol_rate.map(|x| x as i64))
        .bind(&p.modulation)
        .bind(enabled)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_mux(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM muxes WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Makes the mux due for an EPG grab again (after EIT data could not be stored).
    pub async fn clear_mux_epg_time(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE muxes SET last_epg = NULL WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_mux_epg_time(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE muxes SET last_epg = ? WHERE id = ?")
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Stores the elementary streams of one service (by row id) from the PMT its
    /// stream filter saw – also covers services whose SID/mux row drifted.
    pub async fn set_service_streams(
        &self,
        service_id: i64,
        pmt: &crate::ts::tables::Pmt,
    ) -> Result<bool> {
        if pmt.streams.is_empty() {
            return Ok(false);
        }
        let streams = serde_json::to_string(&pmt.streams)?;
        let r = sqlx::query(
            "UPDATE services SET streams = ?, pcr_pid = ?,
               kind = CASE WHEN kind = 'other' AND ? THEN 'tv' ELSE kind END
             WHERE id = ? AND (streams IS NOT ? OR pcr_pid IS NOT ?)",
        )
        .bind(&streams)
        .bind(pmt.pcr_pid as i64)
        .bind(pmt.streams.iter().any(|s| s.kind.is_video()))
        .bind(service_id)
        .bind(&streams)
        .bind(pmt.pcr_pid as i64)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Updates a service's elementary streams from a PMT seen while streaming.
    /// Returns true when something changed.
    pub async fn update_service_pmt(
        &self,
        mux_id: i64,
        pmt: &crate::ts::tables::Pmt,
    ) -> Result<bool> {
        if pmt.streams.is_empty() {
            return Ok(false);
        }
        let streams = serde_json::to_string(&pmt.streams)?;
        let r = sqlx::query(
            "UPDATE services SET streams = ?, pcr_pid = ?,
               kind = CASE WHEN kind = 'other' AND ? THEN 'tv' ELSE kind END
             WHERE mux_id = ? AND sid = ? AND (streams IS NOT ? OR pcr_pid IS NOT ?)",
        )
        .bind(&streams)
        .bind(pmt.pcr_pid as i64)
        .bind(pmt.streams.iter().any(|s| s.kind.is_video()))
        .bind(mux_id)
        .bind(pmt.program as i64)
        .bind(&streams)
        .bind(pmt.pcr_pid as i64)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Stores a mux scan result. Returns the service ids.
    pub async fn store_scan(&self, found: &FoundMux) -> Result<(i64, Vec<(i64, FoundService)>)> {
        let mux_id = self.upsert_mux(&found.params).await?;
        let n = now();
        sqlx::query(
            "UPDATE muxes SET onid = ?, ts_id = ?, network_name = ?, last_scan = ? WHERE id = ?",
        )
        .bind(found.onid as i64)
        .bind(found.ts_id as i64)
        .bind(&found.network_name)
        .bind(n)
        .bind(mux_id)
        .execute(&self.pool)
        .await?;
        let mut out = Vec::new();
        for s in &found.services {
            sqlx::query(
                "INSERT INTO services(mux_id, sid, name, provider, service_type, kind, lcn, pmt_pid, pcr_pid, streams, scrambled, last_seen)
                 VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(mux_id, sid) DO UPDATE SET name = excluded.name, provider = excluded.provider,
                   service_type = excluded.service_type, kind = excluded.kind, lcn = excluded.lcn, pmt_pid = excluded.pmt_pid,
                   pcr_pid = excluded.pcr_pid,
                   streams = CASE WHEN excluded.streams = '[]' THEN services.streams ELSE excluded.streams END, scrambled = excluded.scrambled, last_seen = excluded.last_seen",
            )
            .bind(mux_id)
            .bind(s.sid as i64)
            .bind(&s.name)
            .bind(&s.provider)
            .bind(s.service_type as i64)
            .bind(&s.kind)
            .bind(s.lcn.map(|x| x as i64))
            .bind(s.pmt_pid as i64)
            .bind(s.pcr_pid as i64)
            .bind(serde_json::to_string(&s.streams)?)
            .bind(s.scrambled)
            .bind(n)
            .execute(&self.pool)
            .await?;
            let id: i64 =
                sqlx::query_scalar("SELECT id FROM services WHERE mux_id = ? AND sid = ?")
                    .bind(mux_id)
                    .bind(s.sid as i64)
                    .fetch_one(&self.pool)
                    .await?;
            out.push((id, s.clone()));
        }
        Ok((mux_id, out))
    }

    pub async fn services(&self, mux_id: Option<i64>) -> Result<Vec<Service>> {
        Ok(match mux_id {
            Some(m) => {
                sqlx::query_as(
                    "SELECT * FROM services WHERE mux_id = ? ORDER BY COALESCE(lcn, 9999), name",
                )
                .bind(m)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as("SELECT * FROM services ORDER BY COALESCE(lcn, 9999), name")
                    .fetch_all(&self.pool)
                    .await?
            }
        })
    }

    pub async fn service(&self, id: i64) -> Result<Option<Service>> {
        Ok(sqlx::query_as("SELECT * FROM services WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// (onid, ts_id, sid, channel_id, mux_id) mapping, for storing EPG from EIT.
    pub async fn service_channel_map(&self) -> Result<Vec<(i64, i64, i64, i64, i64)>> {
        Ok(sqlx::query_as(
            "SELECT COALESCE(m.onid, 0), COALESCE(m.ts_id, 0), s.sid, c.id, m.id FROM channels c
             JOIN services s ON s.id = c.service_id JOIN muxes m ON m.id = s.mux_id",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    // ------------------------------------------------------------ channels

    pub async fn channels(&self) -> Result<Vec<Channel>> {
        Ok(
            sqlx::query_as("SELECT * FROM channels ORDER BY number, name")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn channel(&self, id: i64) -> Result<Option<Channel>> {
        Ok(sqlx::query_as("SELECT * FROM channels WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn channel_by_share(&self, token: &str) -> Result<Option<Channel>> {
        Ok(
            sqlx::query_as("SELECT * FROM channels WHERE share_token = ? AND share_enabled = 1")
                .bind(token)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn channel_for_service(&self, service_id: i64) -> Result<Option<Channel>> {
        Ok(
            sqlx::query_as("SELECT * FROM channels WHERE service_id = ? LIMIT 1")
                .bind(service_id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn next_channel_number(&self) -> Result<i64> {
        let n: Option<i64> = sqlx::query_scalar("SELECT MAX(number) FROM channels")
            .fetch_one(&self.pool)
            .await?;
        Ok(n.unwrap_or(0) + 1)
    }

    pub async fn create_channel(
        &self,
        number: i64,
        name: &str,
        service_id: Option<i64>,
        grp: &str,
    ) -> Result<i64> {
        let r = sqlx::query(
            "INSERT INTO channels(number, name, service_id, grp, created_at) VALUES(?, ?, ?, ?, ?)",
        )
        .bind(number)
        .bind(name)
        .bind(service_id)
        .bind(grp)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(r.last_insert_rowid())
    }

    pub async fn update_channel(&self, c: &Channel) -> Result<()> {
        sqlx::query(
            "UPDATE channels SET number = ?, name = ?, service_id = ?, enabled = ?, grp = ?, icon = ?, epg_id = ?, share_token = ?, share_enabled = ? WHERE id = ?",
        )
        .bind(c.number)
        .bind(&c.name)
        .bind(c.service_id)
        .bind(c.enabled)
        .bind(&c.grp)
        .bind(&c.icon)
        .bind(&c.epg_id)
        .bind(&c.share_token)
        .bind(c.share_enabled)
        .bind(c.id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_channel(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM channels WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Numbers channels in the given order (1..n), the rest after them.
    /// Gives channel `id` the number `number`. Channels from that number up move by one,
    /// but only as far as the first free number, so the rest of the numbering (gaps,
    /// blocks such as 100+) stays as it is. The old number of the channel stays free.
    pub async fn move_channel(&self, id: i64, number: i64) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let others: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, number FROM channels WHERE id != ? AND number >= ? ORDER BY number, name",
        )
        .bind(id)
        .bind(number)
        .fetch_all(&mut *tx)
        .await?;
        let mut next = number;
        let mut shift = Vec::new();
        for (oid, n) in others {
            if n > next {
                break; // a gap: the cascade stops here
            }
            next = n + 1;
            shift.push((oid, n + 1));
        }
        for (oid, n) in shift.iter().rev() {
            sqlx::query("UPDATE channels SET number = ? WHERE id = ?")
                .bind(n)
                .bind(oid)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("UPDATE channels SET number = ? WHERE id = ?")
            .bind(number)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn reorder_channels(&self, ids: &[i64]) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let all: Vec<i64> = sqlx::query_scalar("SELECT id FROM channels ORDER BY number, name")
            .fetch_all(&mut *tx)
            .await?;
        let mut order: Vec<i64> = ids.iter().copied().filter(|i| all.contains(i)).collect();
        for id in all {
            if !order.contains(&id) {
                order.push(id);
            }
        }
        for (i, id) in order.iter().enumerate() {
            sqlx::query("UPDATE channels SET number = ? WHERE id = ?")
                .bind(i as i64 + 1)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    // ------------------------------------------------------------ EPG

    /// Stores programmes from one source. `ota_first` says which one wins where both know
    /// a programme: the broadcast (XMLTV only fills the gaps) or XMLTV.
    pub async fn upsert_epg(
        &self,
        events: &[NewEpg],
        source: EpgSource,
        ota_first: bool,
    ) -> Result<usize> {
        // Same test as `overlaps_much`, in SQL: ?1 = new start, ?2 = new stop.
        macro_rules! clash {
            ($head:literal, $which:literal) => {
                concat!(
                    $head,
                    " FROM epg_events WHERE channel_id = ?3 AND start < ?2 AND stop > ?1 AND ",
                    $which,
                    " AND (MIN(stop, ?2) - MAX(start, ?1)) * 2 > MAX(MIN(stop - start, ?2 - ?1), 1)"
                )
            };
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut n = 0;
        for e in events {
            // 1. Is there something stronger in this place already? For the broadcast that
            //    is also a better EIT table: a weaker one (p/f, another multiplex) only
            //    fills gaps, otherwise a slightly different p/f entry deletes schedule
            //    events that are not sent again (unchanged sections are skipped).
            let stronger = match (source, ota_first) {
                (EpgSource::Ota, true) => Some(clash!(
                    "SELECT 1",
                    "source = 'ota' AND start != ?1 AND ota_rank > ?4"
                )),
                (EpgSource::Ota, false) => Some(clash!(
                    "SELECT 1",
                    "(source != 'ota' OR (start != ?1 AND ota_rank > ?4))"
                )),
                (EpgSource::Xmltv, true) => Some(clash!("SELECT 1", "source = 'ota' AND ?4 = ?4")),
                (EpgSource::Xmltv, false) => None,
            };
            if let Some(q) = stronger {
                let found: Option<i64> = sqlx::query_scalar(q)
                    .bind(e.start)
                    .bind(e.stop)
                    .bind(e.channel_id)
                    .bind(e.rank)
                    .fetch_optional(&mut *tx)
                    .await?;
                if found.is_some() {
                    continue;
                }
            }
            // 2. Remove what this programme replaces – for the broadcast not the neighbours
            //    that merely touch it.
            let replaced = match source {
                EpgSource::Ota => clash!(
                    "DELETE",
                    "start != ?1 AND (source != 'ota' OR ota_rank <= ?4)"
                ),
                // broadcast programmes left here overlap only a little when they come first
                EpgSource::Xmltv if ota_first => {
                    clash!("DELETE", "start != ?1 AND source != 'ota' AND ?4 = ?4")
                }
                // guides, too, let programmes run a minute into the next one
                EpgSource::Xmltv => clash!("DELETE", "start != ?1 AND ?4 = ?4"),
            };
            sqlx::query(replaced)
                .bind(e.start)
                .bind(e.stop)
                .bind(e.channel_id)
                .bind(e.rank)
                .execute(&mut *tx)
                .await?;
            // 3. Store it. What may be overwritten at the same start was settled in step 1,
            //    except between EIT tables. A description missing from the new entry is kept
            //    as long as it is still the same programme.
            let r = sqlx::query(
                "INSERT INTO epg_events(channel_id, start, stop, title, summary, description, genre, rating, source, ota_rank)
                 VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(channel_id, start) DO UPDATE SET stop = excluded.stop, title = excluded.title,
                   summary = excluded.summary,
                   description = CASE WHEN excluded.description != '' OR excluded.title != epg_events.title
                     THEN excluded.description ELSE epg_events.description END,
                   genre = excluded.genre, rating = excluded.rating, source = excluded.source,
                   ota_rank = excluded.ota_rank
                 WHERE excluded.source != epg_events.source OR excluded.source != 'ota'
                   OR excluded.ota_rank >= epg_events.ota_rank",
            )
            .bind(e.channel_id)
            .bind(e.start)
            .bind(e.stop)
            .bind(&e.title)
            .bind(&e.summary)
            .bind(&e.description)
            .bind(&e.genre)
            .bind(e.rating)
            .bind(source.as_str())
            .bind(e.rank)
            .execute(&mut *tx)
            .await?;
            n += r.rows_affected() as usize;
        }
        tx.commit().await?;
        if n > 0 {
            epg_changed();
        }
        Ok(n)
    }

    /// (event id, channel id, start, stop) of programmes overlapping `from..to` – just
    /// what is needed to find each channel's current and next programme.
    pub async fn epg_slots(&self, from: i64, to: i64) -> Result<Vec<(i64, i64, i64, i64)>> {
        Ok(sqlx::query_as(
            "SELECT id, channel_id, start, stop FROM epg_events WHERE stop > ? AND start < ? ORDER BY channel_id, start",
        )
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn epg_range(
        &self,
        channel_id: Option<i64>,
        from: i64,
        to: i64,
    ) -> Result<Vec<EpgEvent>> {
        Ok(match channel_id {
            Some(c) => sqlx::query_as("SELECT * FROM epg_events WHERE channel_id = ? AND stop > ? AND start < ? ORDER BY start")
                .bind(c)
                .bind(from)
                .bind(to)
                .fetch_all(&self.pool)
                .await?,
            None => sqlx::query_as("SELECT * FROM epg_events WHERE stop > ? AND start < ? ORDER BY channel_id, start")
                .bind(from)
                .bind(to)
                .fetch_all(&self.pool)
                .await?,
        })
    }

    pub async fn epg_event(&self, id: i64) -> Result<Option<EpgEvent>> {
        Ok(sqlx::query_as("SELECT * FROM epg_events WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn epg_count(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM epg_events WHERE stop > ?")
                .bind(now())
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Removes finished programmes (older than `keep_past_secs`), programmes of channels
    /// that no longer exist and ones absurdly far in the future, then lets SQLite tidy up
    /// its statistics and give free pages back – the database never needs manual care.
    pub async fn epg_cleanup(&self, keep_past_secs: i64) -> Result<u64> {
        let n = now();
        let mut removed = sqlx::query("DELETE FROM epg_events WHERE stop < ? OR start > ?")
            .bind(n - keep_past_secs)
            .bind(n + 60 * 86_400)
            .execute(&self.pool)
            .await?
            .rows_affected();
        removed +=
            sqlx::query("DELETE FROM epg_events WHERE channel_id NOT IN (SELECT id FROM channels)")
                .execute(&self.pool)
                .await?
                .rows_affected();
        if removed > 0 {
            epg_changed();
        }
        let _ = sqlx::query("PRAGMA optimize").execute(&self.pool).await;
        // compact when more than a quarter of the file is free pages (and > 8 MiB)
        let free: i64 = sqlx::query_scalar("PRAGMA freelist_count")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);
        let total: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);
        let page: i64 = sqlx::query_scalar("PRAGMA page_size")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(4096);
        if total > 0
            && free * 4 > total
            && free * page > (8 << 20)
            && sqlx::query("VACUUM").execute(&self.pool).await.is_ok()
        {
            tracing::info!("database compacted ({} MiB freed)", (free * page) >> 20);
        }
        if removed > 0 {
            tracing::debug!(target: "epg", "EPG cleanup: {removed} old programmes removed");
        }
        Ok(removed)
    }

    // ------------------------------------------------------------ recordings

    pub async fn recordings(&self) -> Result<Vec<Recording>> {
        Ok(
            sqlx::query_as("SELECT * FROM recordings ORDER BY start DESC")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn recording(&self, id: i64) -> Result<Option<Recording>> {
        Ok(sqlx::query_as("SELECT * FROM recordings WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn recordings_by_status(&self, status: &str) -> Result<Vec<Recording>> {
        Ok(
            sqlx::query_as("SELECT * FROM recordings WHERE status = ? ORDER BY start")
                .bind(status)
                .fetch_all(&self.pool)
                .await?,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_recording(
        &self,
        channel: &Channel,
        title: &str,
        description: &str,
        start: i64,
        stop: i64,
        pre: i64,
        post: i64,
    ) -> Result<i64> {
        let r = sqlx::query(
            "INSERT INTO recordings(channel_id, channel_name, title, description, start, stop, pre_padding, post_padding, status, created_at)
             VALUES(?, ?, ?, ?, ?, ?, ?, ?, 'scheduled', ?)",
        )
        .bind(channel.id)
        .bind(&channel.name)
        .bind(title)
        .bind(description)
        .bind(start)
        .bind(stop)
        .bind(pre)
        .bind(post)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(r.last_insert_rowid())
    }

    pub async fn set_recording_status(&self, id: i64, status: &str, error: &str) -> Result<()> {
        sqlx::query("UPDATE recordings SET status = ?, error = ? WHERE id = ?")
            .bind(status)
            .bind(error)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_recording_file(
        &self,
        id: i64,
        file: &str,
        size: i64,
        duration: f64,
    ) -> Result<()> {
        sqlx::query("UPDATE recordings SET file = ?, size = ?, duration = ? WHERE id = ?")
            .bind(file)
            .bind(size)
            .bind(duration)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn update_recording_times(
        &self,
        id: i64,
        title: &str,
        start: i64,
        stop: i64,
    ) -> Result<()> {
        sqlx::query("UPDATE recordings SET title = ?, start = ?, stop = ? WHERE id = ?")
            .bind(title)
            .bind(start)
            .bind(stop)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_recording(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM recordings WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn recording_exists(&self, channel_id: i64, start: i64) -> Result<bool> {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM recordings WHERE channel_id = ? AND start = ?",
        )
        .bind(channel_id)
        .bind(start)
        .fetch_one(&self.pool)
        .await?;
        Ok(n > 0)
    }

    pub async fn set_recording_autorec(&self, id: i64, autorec_id: i64) -> Result<()> {
        sqlx::query("UPDATE recordings SET autorec_id = ? WHERE id = ?")
            .bind(autorec_id)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------ autorec

    pub async fn autorecs(&self) -> Result<Vec<AutoRec>> {
        Ok(sqlx::query_as("SELECT * FROM autorec ORDER BY name")
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn create_autorec(
        &self,
        name: &str,
        pattern: &str,
        channel_id: Option<i64>,
        enabled: bool,
    ) -> Result<i64> {
        let r = sqlx::query("INSERT INTO autorec(name, pattern, channel_id, enabled, created_at) VALUES(?, ?, ?, ?, ?)")
            .bind(name)
            .bind(pattern)
            .bind(channel_id)
            .bind(enabled)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(r.last_insert_rowid())
    }

    pub async fn update_autorec(
        &self,
        id: i64,
        name: &str,
        pattern: &str,
        channel_id: Option<i64>,
        enabled: bool,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE autorec SET name = ?, pattern = ?, channel_id = ?, enabled = ? WHERE id = ?",
        )
        .bind(name)
        .bind(pattern)
        .bind(channel_id)
        .bind(enabled)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_autorec(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM autorec WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------ tokens

    pub async fn tokens(&self) -> Result<Vec<AccessToken>> {
        Ok(sqlx::query_as("SELECT * FROM access_tokens ORDER BY name")
            .fetch_all(&self.pool)
            .await?)
    }

    /// `base`, or `base-2`, `base-3`… – the first login no other account has.
    pub async fn free_login(&self, base: &str, except: Option<i64>) -> Result<String> {
        let mut n = 1;
        loop {
            let cand = if n == 1 {
                base.to_string()
            } else {
                format!("{base}-{n}")
            };
            let taken: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM access_tokens WHERE username = ? COLLATE NOCASE",
            )
            .bind(&cand)
            .fetch_optional(&self.pool)
            .await?;
            if taken.is_none() || taken == except {
                return Ok(cand);
            }
            n += 1;
        }
    }

    pub async fn token_by_id(&self, id: i64) -> Result<Option<AccessToken>> {
        Ok(sqlx::query_as("SELECT * FROM access_tokens WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn token_by_login(&self, login: &str) -> Result<Option<AccessToken>> {
        Ok(sqlx::query_as(
            "SELECT * FROM access_tokens WHERE username = ? COLLATE NOCASE AND enabled = 1",
        )
        .bind(login)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn token_by_value(&self, token: &str) -> Result<Option<AccessToken>> {
        Ok(
            sqlx::query_as("SELECT * FROM access_tokens WHERE token = ? AND enabled = 1")
                .bind(token)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// An access token (`login` None) or a TV user (login + password).
    pub async fn create_token(
        &self,
        name: &str,
        login: Option<&str>,
        token: &str,
        cidrs: &str,
        can_record: bool,
        kind: &str,
    ) -> Result<i64> {
        let r = sqlx::query(
            "INSERT INTO access_tokens(name, username, token, allow_cidrs, can_record, kind, created_at) VALUES(?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(login)
        .bind(token)
        .bind(cidrs)
        .bind(can_record)
        .bind(kind)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(r.last_insert_rowid())
    }

    pub async fn update_token(&self, t: &AccessToken) -> Result<()> {
        sqlx::query(
            "UPDATE access_tokens SET name = ?, username = ?, token = ?, allow_cidrs = ?, enabled = ?, can_record = ? WHERE id = ?",
        )
        .bind(&t.name)
        .bind(&t.username)
        .bind(&t.token)
        .bind(&t.allow_cidrs)
        .bind(t.enabled)
        .bind(t.can_record)
        .bind(t.id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn touch_token(&self, id: i64, ip: &str) -> Result<()> {
        sqlx::query("UPDATE access_tokens SET last_used = ?, last_ip = ? WHERE id = ?")
            .bind(now())
            .bind(ip)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_token(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM access_tokens WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod epg_tests {
    use super::*;

    fn ev(ch: i64, start: i64, stop: i64, title: &str, rank: i64) -> NewEpg {
        NewEpg {
            channel_id: ch,
            start,
            stop,
            title: title.into(),
            summary: String::new(),
            description: String::new(),
            genre: String::new(),
            rating: None,
            rank,
        }
    }

    async fn titles(db: &Db, ch: i64) -> Vec<String> {
        db.epg_range(Some(ch), 0, i64::MAX)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.title)
            .collect()
    }

    #[tokio::test]
    async fn neighbours_overlapping_a_little_are_kept() {
        let db = Db::memory().await.unwrap();
        let ch = db.create_channel(1, "TVP1", None, "").await.unwrap();
        let t = 2_000_000_000;
        // a cable headend that rounds durations up: each event runs 1 min into the next
        db.upsert_epg(
            &[
                ev(ch, t, t + 3660, "A", 3),
                ev(ch, t + 3600, t + 5460, "B", 3),
                ev(ch, t + 5400, t + 7260, "C", 3),
            ],
            EpgSource::Ota,
            false,
        )
        .await
        .unwrap();
        assert_eq!(titles(&db, ch).await, ["A", "B", "C"]);
        // a real schedule change still replaces the old event
        db.upsert_epg(
            &[ev(ch, t + 3900, t + 5700, "B2", 3)],
            EpgSource::Ota,
            false,
        )
        .await
        .unwrap();
        assert_eq!(titles(&db, ch).await, ["A", "B2", "C"]);
    }

    #[tokio::test]
    async fn present_following_does_not_wipe_the_schedule() {
        let db = Db::memory().await.unwrap();
        let ch = db.create_channel(1, "TVP1", None, "").await.unwrap();
        let t = 2_000_000_000;
        db.upsert_epg(
            &[
                ev(ch, t, t + 1800, "S1", 3),
                ev(ch, t + 1800, t + 3600, "S2", 3),
            ],
            EpgSource::Ota,
            false,
        )
        .await
        .unwrap();
        // p/f (or EIT-other) with different timing: fills nothing, deletes nothing
        db.upsert_epg(&[ev(ch, t + 120, t + 3500, "PF", 1)], EpgSource::Ota, false)
            .await
            .unwrap();
        assert_eq!(titles(&db, ch).await, ["S1", "S2"]);
        // same start: the weaker table does not overwrite the title either
        db.upsert_epg(&[ev(ch, t, t + 1800, "PF0", 0)], EpgSource::Ota, false)
            .await
            .unwrap();
        assert_eq!(titles(&db, ch).await, ["S1", "S2"]);
        // but it fills a gap
        db.upsert_epg(
            &[ev(ch, t + 3600, t + 5400, "PF2", 1)],
            EpgSource::Ota,
            false,
        )
        .await
        .unwrap();
        assert_eq!(titles(&db, ch).await, ["S1", "S2", "PF2"]);
        // and the schedule later replaces it
        db.upsert_epg(
            &[ev(ch, t + 3660, t + 5400, "S3", 3)],
            EpgSource::Ota,
            false,
        )
        .await
        .unwrap();
        assert_eq!(titles(&db, ch).await, ["S1", "S2", "S3"]);
        // XMLTV still overrides everything it overlaps
        db.upsert_epg(&[ev(ch, t + 60, t + 3500, "X", 3)], EpgSource::Xmltv, false)
            .await
            .unwrap();
        assert_eq!(titles(&db, ch).await, ["X", "S3"]);
    }

    /// XMLTV only fills the gaps, in whatever order the two sources arrive.
    #[tokio::test]
    async fn xmltv_fills_gaps_only() {
        let db = Db::memory().await.unwrap();
        let ch = db.create_channel(1, "TVP1", None, "").await.unwrap();
        let t = 2_000_000_000;
        let h = 3600;
        let xmltv = [
            ev(ch, t, t + h, "x0", 3),
            ev(ch, t + h, t + 2 * h, "x1", 3),
            ev(ch, t + 2 * h - 60, t + 3 * h, "x2", 3),
        ];
        db.upsert_epg(&xmltv, EpgSource::Xmltv, true).await.unwrap();
        assert_eq!(titles(&db, ch).await, ["x0", "x1", "x2"]);
        // the broadcast takes its place back: same start, and a shifted one
        let ota = [
            ev(ch, t, t + h, "A", 3),
            ev(ch, t + h + 300, t + 2 * h, "B", 1),
        ];
        db.upsert_epg(&ota, EpgSource::Ota, true).await.unwrap();
        assert_eq!(titles(&db, ch).await, ["A", "B", "x2"]);
        // the next import does not touch it, but updates its own entries
        let mut again = xmltv.clone();
        again[2].title = "x2 new".into();
        db.upsert_epg(&again, EpgSource::Xmltv, true).await.unwrap();
        assert_eq!(titles(&db, ch).await, ["A", "B", "x2 new"]);
    }

    /// XMLTV first: a broadcast entry with another start does not appear next to it.
    #[tokio::test]
    async fn preferred_xmltv_is_not_doubled() {
        let db = Db::memory().await.unwrap();
        let ch = db.create_channel(1, "TVP1", None, "").await.unwrap();
        let t = 2_000_000_000;
        db.upsert_epg(&[ev(ch, t, t + 3600, "x", 3)], EpgSource::Xmltv, false)
            .await
            .unwrap();
        for start in [t, t + 300] {
            db.upsert_epg(&[ev(ch, start, t + 3600, "ota", 3)], EpgSource::Ota, false)
                .await
                .unwrap();
        }
        assert_eq!(titles(&db, ch).await, ["x"]);
    }
}
