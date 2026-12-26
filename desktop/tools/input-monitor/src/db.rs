//! SQLite storage layer preserving exact legacy schema, WAL mode, recovery, and query boundaries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveTime, TimeZone};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, ErrorCode, OpenFlags, params, params_from_iter};

use crate::categories::{AppCategoryMap, key_buckets};
use crate::models::{
    AppCategory, AppUsageSummary, DaySummary, FrontAppSession, InputEventKind, InputEventRecord,
    KeyHeatItem,
};

pub fn day_string(date: DateTime<FixedOffset>) -> String {
    date.with_timezone(&Local).format("%Y-%m-%d").to_string()
}

pub fn to_unix_f64(value: DateTime<FixedOffset>) -> f64 {
    value.timestamp() as f64 + (value.timestamp_subsec_millis() as f64 / 1000.0)
}

/// Local calendar-day bounds: inclusive `start`, exclusive `end` in Unix seconds.
pub fn day_range(day: &str) -> (f64, f64) {
    let Some(parsed) = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok() else {
        let now = Local::now().timestamp() as f64;
        return (now, now);
    };
    let start = local_midnight_unix(parsed);
    let end = parsed
        .succ_opt()
        .map(local_midnight_unix)
        .unwrap_or(start + 86_400.0);
    (start, end)
}

pub fn local_midnight_unix(date: NaiveDate) -> f64 {
    let naive = date.and_time(NaiveTime::MIN);
    let resolved = Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&naive).latest())
        .unwrap_or_else(Local::now);
    resolved.timestamp() as f64
}

pub struct MonitorDatabase {
    conn: Arc<Mutex<Connection>>,
    pub recovery_notice: Option<String>,
}

impl Clone for MonitorDatabase {
    fn clone(&self) -> Self {
        Self {
            conn: Arc::clone(&self.conn),
            recovery_notice: self.recovery_notice.clone(),
        }
    }
}

impl MonitorDatabase {
    pub fn open_history(directory: &Path) -> Result<Self> {
        fs::create_dir_all(directory)
            .with_context(|| format!("create data directory '{}'", directory.display()))?;
        const ORIGINAL: &str = "input-monitor.db";
        const PREFIX: &str = "input-monitor.recovered-";

        let mut generation: u64 = 0;
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(text) = name.to_str() else {
                    continue;
                };
                if let Some(stem) = text
                    .strip_prefix(PREFIX)
                    .and_then(|s| s.strip_suffix(".db"))
                    && let Ok(num) = stem.parse::<u64>()
                {
                    generation = generation.max(num);
                }
            }
        }

        let name_for = |idx: u64| {
            if idx == 0 {
                ORIGINAL.to_string()
            } else {
                format!("{PREFIX}{idx}.db")
            }
        };

        let candidate = directory.join(name_for(generation));
        let mut db = match Self::open(&candidate) {
            Ok(db) => db,
            Err(err) if is_corruption_error(&err) => {
                // Keep the damaged database and its WAL/SHM journals intact for offline recovery.
                generation = generation.checked_add(1).context("recovery generation overflow")?;
                let next_path = directory.join(name_for(generation));
                Self::open(&next_path)?
            }
            Err(err) => return Err(err),
        };

        if generation > 0 {
            db.recovery_notice = Some(format!(
                "历史数据库 {} 已保留。当前使用 {}。",
                name_for(generation - 1),
                name_for(generation)
            ));
        }
        Ok(db)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("create database directory '{}'", parent.display()))?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .with_context(|| format!("open SQLite database '{}'", path.display()))?;
        Self::init_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory SQLite database")?;
        Self::init_connection(conn)
    }

    fn init_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(2))
            .context("set SQLite busy timeout")?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
            .context("configure SQLite WAL pragmas")?;
        migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            recovery_notice: None,
        })
    }

    pub fn run<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        self.run(|conn| Ok(conn.execute_batch(sql)?))
    }

    pub fn sqlite_version(&self) -> Result<String> {
        self.run(|conn| Ok(conn.query_row("SELECT sqlite_version();", [], |r| r.get(0))?))
    }
}

fn is_corruption_error(error: &anyhow::Error) -> bool {
    for cause in error.chain() {
        if let Some(rusqlite::Error::SqliteFailure(ffi, _)) = cause.downcast_ref::<rusqlite::Error>()
            && matches!(ffi.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        {
            return true;
        }
    }
    false
}

fn add_column_if_missing(conn: &Connection, table: &str, column: &str, definition: &str) -> Result<()> {
    let sql = format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1;");
    let count: i64 = conn.query_row(&sql, params![column], |row| row.get(0))?;
    if count == 0 {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {definition};"))?;
    }
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL,
            ts REAL NOT NULL,
            x REAL,
            y REAL,
            key_code INTEGER,
            key_bucket TEXT,
            characters TEXT,
            modifiers INTEGER DEFAULT 0,
            scroll_delta INTEGER DEFAULT 0,
            is_auto_repeat INTEGER DEFAULT 0
        );
        "#,
    )?;
    add_column_if_missing(conn, "events", "key_bucket", "TEXT")?;
    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_events_ts ON events(ts);
        CREATE INDEX IF NOT EXISTS idx_events_kind_ts ON events(kind, ts);
        CREATE TABLE IF NOT EXISTS track_points (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts REAL NOT NULL,
            x REAL NOT NULL,
            y REAL NOT NULL,
            move_delta REAL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_track_ts ON track_points(ts);
        CREATE TABLE IF NOT EXISTS app_usage (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            bundle_id TEXT NOT NULL,
            app_name TEXT NOT NULL,
            window_title TEXT,
            category TEXT NOT NULL,
            start_ts REAL NOT NULL,
            end_ts REAL NOT NULL,
            duration REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_app_usage_start ON app_usage(start_ts);
        CREATE TABLE IF NOT EXISTS daily_stats (
            day TEXT PRIMARY KEY,
            key_count INTEGER DEFAULT 0,
            click_count INTEGER DEFAULT 0,
            scroll_count INTEGER DEFAULT 0,
            key_duration_ms INTEGER DEFAULT 0,
            move_distance REAL DEFAULT 0,
            active_input_seconds REAL DEFAULT 0,
            active_app_seconds REAL DEFAULT 0,
            updated_at REAL
        );
        "#,
    )?;
    // Scrub any legacy rows that may have captured raw key codes, typed characters,
    // click coordinates, modifier flags, or window titles.
    conn.execute_batch(
        r#"
        UPDATE events
        SET key_bucket = CASE
                WHEN kind IN ('keyDown', 'keyUp') THEN COALESCE(key_bucket, '其他按键')
                WHEN kind = 'flagsChanged' THEN COALESCE(key_bucket, '修饰键')
                ELSE key_bucket
            END,
            key_code = NULL,
            characters = NULL,
            modifiers = 0,
            x = NULL,
            y = NULL
        WHERE key_code IS NOT NULL
           OR characters IS NOT NULL
           OR modifiers != 0
           OR x IS NOT NULL
           OR y IS NOT NULL;
        UPDATE app_usage
        SET window_title = NULL
        WHERE window_title IS NOT NULL;
        "#,
    )?;
    Ok(())
}

#[derive(Clone)]
pub struct EventRepository {
    db: MonitorDatabase,
    categories: AppCategoryMap,
}

impl EventRepository {
    pub fn new(db: MonitorDatabase, categories: AppCategoryMap) -> Self {
        Self { db, categories }
    }

    pub fn database(&self) -> &MonitorDatabase {
        &self.db
    }

    pub fn insert_events(&self, records: &[InputEventRecord]) -> Result<()> {
        self.db.run(|conn| {
            let tx = conn.transaction()?;
            insert_events_tx(&tx, records)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn insert_track_points(&self, records: &[InputEventRecord]) -> Result<()> {
        self.db.run(|conn| {
            let tx = conn.transaction()?;
            insert_track_points_tx(&tx, records)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn insert_batch(&self, records: &[InputEventRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        self.db.run(|conn| {
            let tx = conn.transaction()?;
            insert_events_tx(&tx, records)?;
            insert_track_points_tx(&tx, records)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn insert_app_session(&self, session: &FrontAppSession) -> Result<()> {
        let Some(end) = session.end else {
            return Ok(());
        };
        let duration = (end - session.start).num_milliseconds() as f64 / 1000.0;
        if duration < 1.0 {
            return Ok(());
        }
        self.db.run(|conn| {
            conn.execute(
                r#"
                INSERT INTO app_usage (bundle_id, app_name, window_title, category, start_ts, end_ts, duration)
                VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6);
                "#,
                params![
                    session.bundle_id,
                    session.app_name,
                    session.category.as_storage(),
                    to_unix_f64(session.start),
                    to_unix_f64(end),
                    duration
                ],
            )?;
            Ok(())
        })
    }

    pub fn merge_daily_stats(&self, day: &str, delta: &DaySummary) -> Result<()> {
        let updated = Local::now().timestamp() as f64;
        self.db.run(|conn| {
            conn.execute(
                r#"
                INSERT INTO daily_stats (
                    day, key_count, click_count, scroll_count, key_duration_ms,
                    move_distance, active_input_seconds, active_app_seconds, updated_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                ON CONFLICT(day) DO UPDATE SET
                    key_count = key_count + excluded.key_count,
                    click_count = click_count + excluded.click_count,
                    scroll_count = scroll_count + excluded.scroll_count,
                    key_duration_ms = key_duration_ms + excluded.key_duration_ms,
                    move_distance = move_distance + excluded.move_distance,
                    active_input_seconds = active_input_seconds + excluded.active_input_seconds,
                    active_app_seconds = active_app_seconds + excluded.active_app_seconds,
                    updated_at = excluded.updated_at;
                "#,
                params![
                    day,
                    delta.key_count,
                    delta.click_count,
                    delta.scroll_count,
                    delta.key_duration_ms,
                    delta.move_distance,
                    delta.active_input_seconds,
                    delta.active_app_seconds,
                    updated
                ],
            )?;
            Ok(())
        })
    }

    pub fn day_summary_for(&self, day: &str) -> Result<DaySummary> {
        self.db.run(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT key_count, click_count, scroll_count, key_duration_ms,
                       move_distance, active_input_seconds, active_app_seconds
                FROM daily_stats WHERE day = ?1;
                "#,
            )?;
            let mut rows = stmt.query(params![day])?;
            let mut summary = DaySummary {
                day: day.to_string(),
                ..Default::default()
            };
            if let Some(row) = rows.next()? {
                summary.key_count = row.get(0)?;
                summary.click_count = row.get(1)?;
                summary.scroll_count = row.get(2)?;
                summary.key_duration_ms = row.get(3)?;
                summary.move_distance = row.get(4)?;
                summary.active_input_seconds = row.get(5)?;
                summary.active_app_seconds = row.get(6)?;
            }
            Ok(summary)
        })
    }

    pub fn day_summaries(&self, start_day: &str, end_day: &str) -> Result<BTreeMap<String, DaySummary>> {
        self.db.run(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT day, key_count, click_count, scroll_count, key_duration_ms,
                       move_distance, active_input_seconds, active_app_seconds
                FROM daily_stats WHERE day BETWEEN ?1 AND ?2;
                "#,
            )?;
            let rows = stmt.query_map(params![start_day, end_day], |row| {
                Ok(DaySummary {
                    day: row.get(0)?,
                    key_count: row.get(1)?,
                    click_count: row.get(2)?,
                    scroll_count: row.get(3)?,
                    key_duration_ms: row.get(4)?,
                    move_distance: row.get(5)?,
                    active_input_seconds: row.get(6)?,
                    active_app_seconds: row.get(7)?,
                })
            })?;
            let mut result = BTreeMap::new();
            for row in rows {
                let item = row?;
                result.insert(item.day.clone(), item);
            }
            Ok(result)
        })
    }

    pub fn hourly_counts(&self, day: &str, kinds: &[&str]) -> Result<BTreeMap<i32, i32>> {
        if kinds.is_empty() {
            return Ok(BTreeMap::new());
        }
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let sql = format!(
                r#"
                SELECT CAST(strftime('%H', datetime(ts, 'unixepoch', 'localtime')) AS INTEGER) AS hour, COUNT(*)
                FROM events
                WHERE ts >= ?1 AND ts < ?2 AND kind IN ({}) AND is_auto_repeat = 0
                GROUP BY hour;
                "#,
                placeholders(3, kinds.len())
            );
            let mut values = vec![SqlValue::Real(start), SqlValue::Real(end)];
            bind_kinds(&mut values, kinds);
            read_int_map(conn, &sql, values)
        })
    }

    pub fn hourly_app_seconds(
        &self,
        day: &str,
        category_filter: Option<AppCategory>,
    ) -> Result<BTreeMap<i32, f64>> {
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT bundle_id,
                       CAST(strftime('%H', datetime(start_ts, 'unixepoch', 'localtime')) AS INTEGER) AS hour,
                       SUM(duration)
                FROM app_usage
                WHERE start_ts >= ?1 AND start_ts < ?2
                GROUP BY bundle_id, hour;
                "#,
            )?;
            let mut rows = stmt.query(params![start, end])?;
            let mut result = BTreeMap::new();
            while let Some(row) = rows.next()? {
                let bundle: String = row.get(0)?;
                if !self.matches_category(&bundle, category_filter) {
                    continue;
                }
                let hour: i32 = row.get(1)?;
                let duration: f64 = row.get(2)?;
                *result.entry(hour).or_insert(0.0) += duration;
            }
            Ok(result)
        })
    }

    pub fn per_day_app_seconds(
        &self,
        start_day: &str,
        end_day: &str,
        category_filter: Option<AppCategory>,
    ) -> Result<BTreeMap<String, f64>> {
        let start = day_range(start_day).0;
        let end = day_range(end_day).1;
        self.db.run(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT bundle_id,
                       strftime('%Y-%m-%d', datetime(start_ts, 'unixepoch', 'localtime')) AS day,
                       SUM(duration)
                FROM app_usage
                WHERE start_ts >= ?1 AND start_ts < ?2
                GROUP BY bundle_id, day;
                "#,
            )?;
            let mut rows = stmt.query(params![start, end])?;
            let mut result = BTreeMap::new();
            while let Some(row) = rows.next()? {
                let bundle: String = row.get(0)?;
                if !self.matches_category(&bundle, category_filter) {
                    continue;
                }
                let day: String = row.get(1)?;
                let duration: f64 = row.get(2)?;
                *result.entry(day).or_insert(0.0) += duration;
            }
            Ok(result)
        })
    }

    pub fn app_seconds_by_day(
        &self,
        start_day: &str,
        end_day: &str,
    ) -> Result<BTreeMap<String, f64>> {
        let start = day_range(start_day).0;
        let end = day_range(end_day).1;
        self.db.run(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT strftime('%Y-%m-%d', datetime(start_ts, 'unixepoch', 'localtime')) AS day,
                       SUM(duration)
                FROM app_usage
                WHERE start_ts >= ?1 AND start_ts < ?2
                GROUP BY day;
                "#,
            )?;
            let mut rows = stmt.query(params![start, end])?;
            let mut result = BTreeMap::new();
            while let Some(row) = rows.next()? {
                let day: String = row.get(0)?;
                let duration: f64 = row.get(1)?;
                result.insert(day, duration);
            }
            Ok(result)
        })
    }

    pub fn per_minute_counts(&self, day: &str, kinds: &[&str]) -> Result<Vec<(i32, i32)>> {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let sql = format!(
                r#"
                SELECT (CAST(strftime('%H', datetime(ts, 'unixepoch', 'localtime')) AS INTEGER) * 60
                        + CAST(strftime('%M', datetime(ts, 'unixepoch', 'localtime')) AS INTEGER)) AS minute,
                       COUNT(*)
                FROM events
                WHERE ts >= ?1 AND ts < ?2 AND kind IN ({}) AND is_auto_repeat = 0
                GROUP BY minute
                ORDER BY minute;
                "#,
                placeholders(3, kinds.len())
            );
            let mut values = vec![SqlValue::Real(start), SqlValue::Real(end)];
            bind_kinds(&mut values, kinds);
            read_minute_counts(conn, &sql, values)
        })
    }

    pub fn per_minute_session_starts(&self, day: &str) -> Result<Vec<(i32, i32)>> {
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let sql = r#"
                SELECT (CAST(strftime('%H', datetime(start_ts, 'unixepoch', 'localtime')) AS INTEGER) * 60
                        + CAST(strftime('%M', datetime(start_ts, 'unixepoch', 'localtime')) AS INTEGER)) AS minute,
                       COUNT(*)
                FROM app_usage
                WHERE start_ts >= ?1 AND start_ts < ?2
                GROUP BY minute
                ORDER BY minute;
            "#;
            read_minute_counts(conn, sql, vec![SqlValue::Real(start), SqlValue::Real(end)])
        })
    }

    pub fn per_day_operation_counts(
        &self,
        start_day: &str,
        end_day: &str,
        kinds: &[&str],
    ) -> Result<BTreeMap<String, i32>> {
        if kinds.is_empty() {
            return Ok(BTreeMap::new());
        }
        let start = day_range(start_day).0;
        let end = day_range(end_day).1;
        self.db.run(|conn| {
            let sql = format!(
                r#"
                SELECT strftime('%Y-%m-%d', datetime(ts, 'unixepoch', 'localtime')) AS day, COUNT(*)
                FROM events
                WHERE ts >= ?1 AND ts < ?2 AND kind IN ({}) AND is_auto_repeat = 0
                GROUP BY day;
                "#,
                placeholders(3, kinds.len())
            );
            let mut values = vec![SqlValue::Real(start), SqlValue::Real(end)];
            bind_kinds(&mut values, kinds);
            read_string_int_map(conn, &sql, values)
        })
    }

    pub fn per_day_session_starts(
        &self,
        start_day: &str,
        end_day: &str,
    ) -> Result<BTreeMap<String, i32>> {
        let start = day_range(start_day).0;
        let end = day_range(end_day).1;
        self.db.run(|conn| {
            let sql = r#"
                SELECT strftime('%Y-%m-%d', datetime(start_ts, 'unixepoch', 'localtime')) AS day, COUNT(*)
                FROM app_usage
                WHERE start_ts >= ?1 AND start_ts < ?2
                GROUP BY day;
            "#;
            read_string_int_map(conn, sql, vec![SqlValue::Real(start), SqlValue::Real(end)])
        })
    }

    pub fn hourly_event_active_seconds(
        &self,
        day: &str,
        kinds: &[&str],
        include_track_points: bool,
    ) -> Result<BTreeMap<i32, f64>> {
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let mut buckets: BTreeMap<i32, BTreeSet<i32>> = BTreeMap::new();
            collect_event_minutes_into_buckets(
                conn,
                "events",
                Some(kinds),
                start,
                end,
                60,
                &mut buckets,
            )?;
            if include_track_points {
                collect_event_minutes_into_buckets(
                    conn,
                    "track_points",
                    None,
                    start,
                    end,
                    60,
                    &mut buckets,
                )?;
            }
            Ok(seconds_by_hour(&buckets))
        })
    }

    pub fn per_day_event_active_seconds(
        &self,
        start_day: &str,
        end_day: &str,
        kinds: &[&str],
        include_track_points: bool,
    ) -> Result<BTreeMap<String, f64>> {
        let start = day_range(start_day).0;
        let end = day_range(end_day).1;
        self.db.run(|conn| {
            let mut buckets: BTreeMap<i32, BTreeSet<i32>> = BTreeMap::new();
            collect_event_minutes_into_buckets(
                conn,
                "events",
                Some(kinds),
                start,
                end,
                1440,
                &mut buckets,
            )?;
            if include_track_points {
                collect_event_minutes_into_buckets(
                    conn,
                    "track_points",
                    None,
                    start,
                    end,
                    1440,
                    &mut buckets,
                )?;
            }
            Ok(day_bucket_seconds(&buckets, start))
        })
    }

    pub fn hourly_interaction_seconds(
        &self,
        day: &str,
        category_filter: Option<AppCategory>,
    ) -> Result<BTreeMap<i32, f64>> {
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let mut buckets: BTreeMap<i32, BTreeSet<i32>> = BTreeMap::new();
            collect_event_minutes_into_buckets(conn, "events", None, start, end, 60, &mut buckets)?;
            collect_event_minutes_into_buckets(
                conn,
                "track_points",
                None,
                start,
                end,
                60,
                &mut buckets,
            )?;
            self.collect_session_minutes_into_buckets(
                conn,
                start,
                end,
                category_filter,
                60,
                &mut buckets,
            )?;
            Ok(seconds_by_hour(&buckets))
        })
    }

    pub fn per_day_interaction_seconds(
        &self,
        start_day: &str,
        end_day: &str,
        category_filter: Option<AppCategory>,
    ) -> Result<BTreeMap<String, f64>> {
        let start = day_range(start_day).0;
        let end = day_range(end_day).1;
        self.db.run(|conn| {
            let mut buckets: BTreeMap<i32, BTreeSet<i32>> = BTreeMap::new();
            collect_event_minutes_into_buckets(
                conn,
                "events",
                None,
                start,
                end,
                1440,
                &mut buckets,
            )?;
            collect_event_minutes_into_buckets(
                conn,
                "track_points",
                None,
                start,
                end,
                1440,
                &mut buckets,
            )?;
            self.collect_session_minutes_into_buckets(
                conn,
                start,
                end,
                category_filter,
                1440,
                &mut buckets,
            )?;
            Ok(day_bucket_seconds(&buckets, start))
        })
    }

    pub fn app_usage(&self, start: f64, end: f64) -> Result<Vec<AppUsageSummary>> {
        self.db.run(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT app_name, bundle_id, category, SUM(duration)
                FROM app_usage
                WHERE start_ts >= ?1 AND start_ts < ?2
                GROUP BY bundle_id
                ORDER BY SUM(duration) DESC;
                "#,
            )?;
            let mut rows = stmt.query(params![start, end])?;
            let mut result = Vec::new();
            while let Some(row) = rows.next()? {
                let app_name: String = row.get(0)?;
                let bundle_id: String = row.get(1)?;
                let stored: String = row.get(2)?;
                let fallback = AppCategory::parse(&stored).unwrap_or(AppCategory::Other);
                let mapped = self.categories.category_for(&bundle_id);
                let category = if mapped != AppCategory::Other {
                    mapped
                } else {
                    fallback
                };
                result.push(AppUsageSummary {
                    app_name,
                    bundle_id,
                    category,
                    total_seconds: row.get(3)?,
                });
            }
            Ok(result)
        })
    }

    pub fn key_heat(&self, day: &str, limit: i32) -> Result<Vec<KeyHeatItem>> {
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT COALESCE(key_bucket, '其他按键') AS label, COUNT(*)
                FROM events
                WHERE ts >= ?1 AND ts < ?2 AND kind = 'keyDown' AND is_auto_repeat = 0
                GROUP BY label
                ORDER BY COUNT(*) DESC
                LIMIT ?3;
                "#,
            )?;
            let rows = stmt.query_map(params![start, end, limit], |row| {
                let raw = row
                    .get::<_, Option<String>>(0)?
                    .unwrap_or_else(|| key_buckets::OTHER.to_string());
                Ok(KeyHeatItem {
                    label: sanitize_key_bucket_label(&raw).to_string(),
                    count: row.get(1)?,
                })
            })?;
            let mut result = Vec::new();
            for row in rows {
                result.push(row?);
            }
            Ok(result)
        })
    }

    pub fn track_points(&self, day: &str) -> Result<Vec<(f64, f64)>> {
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let mut stmt = conn.prepare(
                "SELECT x, y FROM track_points WHERE ts >= ?1 AND ts < ?2 ORDER BY ts;",
            )?;
            let rows = stmt.query_map(params![start, end], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut result = Vec::new();
            for row in rows {
                result.push(row?);
            }
            Ok(result)
        })
    }

    pub fn interaction_seconds(&self, day: &str) -> Result<f64> {
        Ok((self.interaction_minutes(day)?.len() as f64) * 60.0)
    }

    pub fn interaction_minutes(&self, day: &str) -> Result<BTreeSet<i32>> {
        let (start, end) = day_range(day);
        self.db.run(|conn| {
            let mut minutes = BTreeSet::new();
            collect_event_minutes(conn, "events", start, end, &mut minutes)?;
            collect_event_minutes(conn, "track_points", start, end, &mut minutes)?;
            collect_session_minutes(conn, start, end, &mut minutes)?;
            Ok(minutes)
        })
    }

    pub fn purge_expired_data(&self, retention_days: i64) -> Result<()> {
        let cutoff = Local::now().fixed_offset() - chrono::Duration::days(retention_days.max(1));
        self.purge(Some(to_unix_f64(cutoff)), Some(&day_string(cutoff)))
    }

    pub fn clear_all_data(&self) -> Result<()> {
        self.purge(None, None)
    }

    fn purge(&self, cutoff_ts: Option<f64>, cutoff_day: Option<&str>) -> Result<()> {
        self.db.run(|conn| {
            let tx = conn.transaction()?;
            delete_rows(&tx, "events", "ts", cutoff_ts)?;
            delete_rows(&tx, "track_points", "ts", cutoff_ts)?;
            delete_rows(&tx, "app_usage", "start_ts", cutoff_ts)?;
            if let Some(day) = cutoff_day {
                tx.execute("DELETE FROM daily_stats WHERE day < ?1;", params![day])?;
            } else {
                tx.execute("DELETE FROM daily_stats;", [])?;
            }
            tx.commit()?;
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })
    }

    fn matches_category(&self, bundle_id: &str, filter: Option<AppCategory>) -> bool {
        match filter {
            None => true,
            Some(expected) => self.categories.category_for(bundle_id) == expected,
        }
    }

    fn collect_session_minutes_into_buckets(
        &self,
        conn: &Connection,
        start: f64,
        end: f64,
        category_filter: Option<AppCategory>,
        bucket_size: i32,
        buckets: &mut BTreeMap<i32, BTreeSet<i32>>,
    ) -> Result<()> {
        let mut stmt = conn.prepare(
            "SELECT bundle_id, start_ts, end_ts FROM app_usage WHERE end_ts > ?1 AND start_ts < ?2;",
        )?;
        let mut rows = stmt.query(params![start, end])?;
        while let Some(row) = rows.next()? {
            let bundle_id: String = row.get(0)?;
            if !self.matches_category(&bundle_id, category_filter) {
                continue;
            }
            let session_start = row.get::<_, f64>(1)?.max(start);
            let session_end = row.get::<_, f64>(2)?.min(end);
            let mut minute = ((session_start - start) / 60.0) as i32;
            // Sessions ending exactly on a minute boundary do not occupy the next minute.
            let last_exclusive = ((session_end - start) / 60.0).ceil() as i32;
            while minute < last_exclusive {
                if minute >= 0 {
                    buckets
                        .entry(minute / bucket_size)
                        .or_default()
                        .insert(minute);
                }
                minute += 1;
            }
        }
        Ok(())
    }
}

fn sanitize_key_bucket_label(raw: &str) -> &'static str {
    match raw {
        key_buckets::LETTER => key_buckets::LETTER,
        key_buckets::DIGIT => key_buckets::DIGIT,
        key_buckets::SYMBOL => key_buckets::SYMBOL,
        key_buckets::WHITESPACE => key_buckets::WHITESPACE,
        key_buckets::EDITING => key_buckets::EDITING,
        key_buckets::NAVIGATION => key_buckets::NAVIGATION,
        key_buckets::MODIFIER => key_buckets::MODIFIER,
        key_buckets::FUNCTION => key_buckets::FUNCTION,
        _ => key_buckets::OTHER,
    }
}

fn insert_events_tx(conn: &Connection, records: &[InputEventRecord]) -> Result<()> {
    let mut stmt = conn.prepare(
        r#"
        INSERT INTO events (kind, ts, x, y, key_code, key_bucket, characters, modifiers, scroll_delta, is_auto_repeat)
        VALUES (?1, ?2, NULL, NULL, NULL, ?3, NULL, 0, ?4, ?5);
        "#,
    )?;
    for record in records {
        if record.kind == InputEventKind::MouseMoveSample {
            continue;
        }
        // Always persist only coarse key buckets; never store raw key codes,
        // typed characters, modifier flags, or click/scroll coordinates.
        let stored_bucket = match record.kind {
            InputEventKind::KeyDown | InputEventKind::KeyUp => Some(
                record
                    .key_bucket
                    .as_deref()
                    .map(sanitize_key_bucket_label)
                    .unwrap_or_else(|| key_buckets::for_vk(record.key_code)),
            ),
            InputEventKind::FlagsChanged => Some(key_buckets::MODIFIER),
            _ => None,
        };
        stmt.execute(params![
            record.kind.as_storage(),
            to_unix_f64(record.wall_time),
            stored_bucket,
            record.scroll_delta,
            if record.is_auto_repeat { 1i32 } else { 0i32 }
        ])?;
    }
    Ok(())
}

fn insert_track_points_tx(conn: &Connection, records: &[InputEventRecord]) -> Result<()> {
    let mut stmt =
        conn.prepare("INSERT INTO track_points (ts, x, y, move_delta) VALUES (?1, ?2, ?3, ?4);")?;
    for record in records {
        if record.kind != InputEventKind::MouseMoveSample {
            continue;
        }
        stmt.execute(params![
            to_unix_f64(record.wall_time),
            record.x.unwrap_or(0.0),
            record.y.unwrap_or(0.0),
            record.move_delta
        ])?;
    }
    Ok(())
}

fn collect_event_minutes_into_buckets(
    conn: &Connection,
    table: &str,
    kinds: Option<&[&str]>,
    start: f64,
    end: f64,
    bucket_size: i32,
    buckets: &mut BTreeMap<i32, BTreeSet<i32>>,
) -> Result<()> {
    if !matches!(table, "events" | "track_points") {
        bail!("unsupported table '{table}'");
    }
    if let Some(k) = kinds
        && k.is_empty()
    {
        return Ok(());
    }
    let mut sql = format!(
        "SELECT DISTINCT CAST((ts - ?1) / 60 AS INTEGER) FROM {table} WHERE ts >= ?2 AND ts < ?3"
    );
    let mut values = vec![
        SqlValue::Real(start),
        SqlValue::Real(start),
        SqlValue::Real(end),
    ];
    if let Some(k) = kinds {
        sql.push_str(&format!(" AND kind IN ({})", placeholders(4, k.len())));
        bind_kinds(&mut values, k);
    }
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    while let Some(row) = rows.next()? {
        let minute: i32 = row.get(0)?;
        if minute >= 0 {
            buckets
                .entry(minute / bucket_size)
                .or_default()
                .insert(minute);
        }
    }
    Ok(())
}

fn collect_event_minutes(
    conn: &Connection,
    table: &str,
    start: f64,
    end: f64,
    minutes: &mut BTreeSet<i32>,
) -> Result<()> {
    if !matches!(table, "events" | "track_points") {
        bail!("unsupported table '{table}'");
    }
    let sql = format!(
        "SELECT DISTINCT CAST((ts - ?1) / 60 AS INTEGER) FROM {table} WHERE ts >= ?2 AND ts < ?3;"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params![start, start, end])?;
    while let Some(row) = rows.next()? {
        let m: i32 = row.get(0)?;
        minutes.insert(m);
    }
    Ok(())
}

fn collect_session_minutes(
    conn: &Connection,
    start: f64,
    end: f64,
    minutes: &mut BTreeSet<i32>,
) -> Result<()> {
    let mut stmt =
        conn.prepare("SELECT start_ts, end_ts FROM app_usage WHERE end_ts > ?1 AND start_ts < ?2;")?;
    let mut rows = stmt.query(params![start, end])?;
    while let Some(row) = rows.next()? {
        let session_start = row.get::<_, f64>(0)?.max(start);
        let session_end = row.get::<_, f64>(1)?.min(end);
        let mut minute = ((session_start - start) / 60.0) as i32;
        let last_exclusive = (((session_end - start) / 60.0).ceil() as i32).min(1440);
        while minute < last_exclusive {
            minutes.insert(minute);
            minute += 1;
        }
    }
    Ok(())
}

fn seconds_by_hour(buckets: &BTreeMap<i32, BTreeSet<i32>>) -> BTreeMap<i32, f64> {
    let mut result = BTreeMap::new();
    for (&hour, minutes) in buckets {
        if (0..24).contains(&hour) {
            result.insert(hour, (minutes.len() as f64) * 60.0);
        }
    }
    result
}

fn day_bucket_seconds(
    buckets: &BTreeMap<i32, BTreeSet<i32>>,
    range_start: f64,
) -> BTreeMap<String, f64> {
    let origin = DateTime::from_timestamp(range_start as i64, 0)
        .map(|utc| utc.with_timezone(&Local).date_naive())
        .unwrap_or_else(|| Local::now().date_naive());
    let mut result = BTreeMap::new();
    for (&day_index, minutes) in buckets {
        if day_index < 0 {
            continue;
        }
        let date = origin + chrono::Duration::days(day_index as i64);
        result.insert(
            date.format("%Y-%m-%d").to_string(),
            (minutes.len() as f64) * 60.0,
        );
    }
    result
}

fn delete_rows(
    conn: &Connection,
    table: &str,
    timestamp_col: &str,
    cutoff: Option<f64>,
) -> Result<()> {
    if let Some(ts) = cutoff {
        conn.execute(
            &format!("DELETE FROM {table} WHERE {timestamp_col} < ?1;"),
            params![ts],
        )?;
    } else {
        conn.execute(&format!("DELETE FROM {table};"), [])?;
    }
    Ok(())
}

fn read_int_map(conn: &Connection, sql: &str, values: Vec<SqlValue>) -> Result<BTreeMap<i32, i32>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut map = BTreeMap::new();
    while let Some(row) = rows.next()? {
        map.insert(row.get(0)?, row.get(1)?);
    }
    Ok(map)
}

fn read_string_int_map(
    conn: &Connection,
    sql: &str,
    values: Vec<SqlValue>,
) -> Result<BTreeMap<String, i32>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut map = BTreeMap::new();
    while let Some(row) = rows.next()? {
        map.insert(row.get(0)?, row.get(1)?);
    }
    Ok(map)
}

fn read_minute_counts(
    conn: &Connection,
    sql: &str,
    values: Vec<SqlValue>,
) -> Result<Vec<(i32, i32)>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        result.push((row.get(0)?, row.get(1)?));
    }
    Ok(result)
}

fn placeholders(start_index: usize, count: usize) -> String {
    (0..count)
        .map(|i| format!("?{}", start_index + i))
        .collect::<Vec<_>>()
        .join(", ")
}

fn bind_kinds(values: &mut Vec<SqlValue>, kinds: &[&str]) {
    for &kind in kinds {
        values.push(SqlValue::Text(kind.to_string()));
    }
}
