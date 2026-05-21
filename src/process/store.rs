//! `process.sqlite` — segment / report / ingest_cursor.
//!
//! Mirrors the [`crate::core::spool`] style: a single rusqlite Connection
//! behind `Arc<Mutex<_>>`, with every operation going through
//! `task::spawn_blocking`. Spool is for in-flight envelopes; this DB is for
//! derived state.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::task;

use crate::core::fs_reader::Cursor as FsCursor;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS segment (
    id               TEXT PRIMARY KEY,
    start_ts         INTEGER NOT NULL,
    end_ts           INTEGER,
    origin           TEXT NOT NULL,
    replaces_json    TEXT,
    hint             TEXT,
    status           TEXT NOT NULL DEFAULT 'active',
    created_at       INTEGER NOT NULL,
    user_description TEXT
);
CREATE INDEX IF NOT EXISTS idx_segment_status_start ON segment(status, start_ts);

CREATE TABLE IF NOT EXISTS report (
    id               TEXT PRIMARY KEY,
    created_at       INTEGER NOT NULL,
    range_start      INTEGER NOT NULL,
    range_end        INTEGER NOT NULL,
    segment_ids_json TEXT NOT NULL,
    body_md          TEXT,
    stale            INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_report_stale ON report(stale);

CREATE TABLE IF NOT EXISTS ingest_cursor (
    id                  INTEGER PRIMARY KEY CHECK (id = 1),
    last_event_id       TEXT,
    last_occurred_at    INTEGER
);
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SegmentOrigin {
    Auto,
    User,
}

impl SegmentOrigin {
    fn as_str(&self) -> &'static str {
        match self {
            SegmentOrigin::Auto => "auto",
            SegmentOrigin::User => "user",
        }
    }
    fn parse(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(SegmentOrigin::Auto),
            "user" => Ok(SegmentOrigin::User),
            other => anyhow::bail!("unknown segment origin: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SegmentStatus {
    Active,
    Suspended,
}

impl SegmentStatus {
    fn as_str(&self) -> &'static str {
        match self {
            SegmentStatus::Active => "active",
            SegmentStatus::Suspended => "suspended",
        }
    }
    fn parse(s: &str) -> Result<Self> {
        match s {
            "active" => Ok(SegmentStatus::Active),
            "suspended" => Ok(SegmentStatus::Suspended),
            other => anyhow::bail!("unknown segment status: {other}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentRow {
    pub id: String,
    pub start_ts: i64,
    pub end_ts: Option<i64>,
    pub origin: SegmentOrigin,
    #[serde(default)]
    pub replaces: Vec<String>,
    pub hint: Option<String>,
    pub status: SegmentStatus,
    pub created_at: i64,
    /// Free-form user note pinned to this segment. Edited via the viewer's
    /// `PATCH /api/segments/:id` and never touched by the auto segmenter
    /// (auto rerun only deletes `origin='auto' AND status='active'` rows).
    #[serde(default)]
    pub user_description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportRow {
    pub id: String,
    pub created_at: i64,
    pub range_start: i64,
    pub range_end: i64,
    pub segment_ids: Vec<String>,
    pub body_md: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SegmentFilter {
    pub from_ts: Option<i64>,
    pub to_ts: Option<i64>,
    pub include_suspended: bool,
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Connection>>,
    db_path: PathBuf,
}

impl Store {
    pub async fn open(db_path: impl AsRef<Path>) -> Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        let path = db_path.clone();
        let conn = task::spawn_blocking(move || -> Result<Connection> {
            let conn = Connection::open(&path)
                .with_context(|| format!("open process db {}", path.display()))?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            conn.pragma_update(None, "foreign_keys", "ON")?;
            conn.execute_batch(SCHEMA)?;
            // Backfill migration: existing databases created before
            // `user_description` was added won't have the column. sqlite
            // returns a "duplicate column" error if it already exists; we
            // swallow that so re-opens are idempotent.
            let _ = conn.execute(
                "ALTER TABLE segment ADD COLUMN user_description TEXT",
                [],
            );
            Ok(conn)
        })
        .await??;

        Ok(Self {
            inner: Arc::new(Mutex::new(conn)),
            db_path,
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    // ---- ingest cursor ----

    pub async fn get_cursor(&self) -> Result<Option<FsCursor>> {
        let conn = self.inner.clone();
        task::spawn_blocking(move || -> Result<Option<FsCursor>> {
            let conn = conn.blocking_lock();
            let row: Option<(Option<String>, Option<i64>)> = conn
                .query_row(
                    "SELECT last_event_id, last_occurred_at FROM ingest_cursor WHERE id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let cursor = match row {
                Some((Some(eid), Some(ts))) => Some(FsCursor {
                    last_event_id: eid,
                    last_occurred_at: millis_to_utc(ts),
                }),
                _ => None,
            };
            Ok(cursor)
        })
        .await?
    }

    pub async fn set_cursor(&self, cursor: &FsCursor) -> Result<()> {
        let conn = self.inner.clone();
        let eid = cursor.last_event_id.clone();
        let ts = cursor.last_occurred_at.timestamp_millis();
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            conn.execute(
                "INSERT INTO ingest_cursor (id, last_event_id, last_occurred_at) VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET last_event_id = excluded.last_event_id,
                                                last_occurred_at = excluded.last_occurred_at",
                params![eid, ts],
            )?;
            Ok(())
        })
        .await?
    }

    // ---- segments ----

    pub async fn list_segments(&self, filter: SegmentFilter) -> Result<Vec<SegmentRow>> {
        let conn = self.inner.clone();
        task::spawn_blocking(move || -> Result<Vec<SegmentRow>> {
            let conn = conn.blocking_lock();
            // We always order by start_ts ASC; filtering composes optional
            // status / range predicates. Use prepared SQL paths per filter
            // to keep things simple instead of dynamically building SQL.
            let mut stmt = conn.prepare(
                "SELECT id, start_ts, end_ts, origin, replaces_json, hint, status, created_at, user_description
                 FROM segment
                 WHERE (?1 = 1 OR status = 'active')
                   AND (?2 IS NULL OR end_ts IS NULL OR end_ts >= ?2)
                   AND (?3 IS NULL OR start_ts <= ?3)
                 ORDER BY start_ts ASC",
            )?;
            let include_suspended = if filter.include_suspended { 1i64 } else { 0i64 };
            let rows = stmt.query_map(
                params![include_suspended, filter.from_ts, filter.to_ts],
                row_to_segment,
            )?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row??);
            }
            Ok(out)
        })
        .await?
    }

    pub async fn get_segment(&self, id: &str) -> Result<Option<SegmentRow>> {
        let conn = self.inner.clone();
        let id = id.to_string();
        task::spawn_blocking(move || -> Result<Option<SegmentRow>> {
            let conn = conn.blocking_lock();
            let row = conn
                .query_row(
                    "SELECT id, start_ts, end_ts, origin, replaces_json, hint, status, created_at, user_description
                     FROM segment WHERE id = ?1",
                    params![id],
                    row_to_segment,
                )
                .optional()?;
            match row {
                Some(r) => Ok(Some(r?)),
                None => Ok(None),
            }
        })
        .await?
    }

    pub async fn insert_segment(&self, seg: &SegmentRow) -> Result<()> {
        let conn = self.inner.clone();
        let seg = seg.clone();
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            let replaces_json = if seg.replaces.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&seg.replaces)?)
            };
            conn.execute(
                "INSERT INTO segment
                   (id, start_ts, end_ts, origin, replaces_json, hint, status, created_at, user_description)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    seg.id,
                    seg.start_ts,
                    seg.end_ts,
                    seg.origin.as_str(),
                    replaces_json,
                    seg.hint,
                    seg.status.as_str(),
                    seg.created_at,
                    seg.user_description,
                ],
            )?;
            Ok(())
        })
        .await?
    }

    pub async fn update_segment_end(&self, id: &str, end_ts: Option<i64>) -> Result<()> {
        let conn = self.inner.clone();
        let id = id.to_string();
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            conn.execute(
                "UPDATE segment SET end_ts = ?1 WHERE id = ?2",
                params![end_ts, id],
            )?;
            Ok(())
        })
        .await?
    }

    pub async fn update_segment_hint(&self, id: &str, hint: Option<&str>) -> Result<()> {
        let conn = self.inner.clone();
        let id = id.to_string();
        let hint = hint.map(|s| s.to_string());
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            conn.execute(
                "UPDATE segment SET hint = ?1 WHERE id = ?2",
                params![hint, id],
            )?;
            Ok(())
        })
        .await?
    }

    /// Set the user-authored description on a segment, or clear it with
    /// `None`. Promotes the segment to `origin='user'` so the description
    /// survives the next segmenter rerun — `delete_auto_segments_from`
    /// only purges `origin='auto'` rows, so once a user has annotated a
    /// segment we own it. Setting back to `None` leaves it user-owned
    /// (intentional: once you've taken a position on a segment, the
    /// boundaries shouldn't snap back to whatever auto re-derived).
    pub async fn update_segment_user_description(
        &self,
        id: &str,
        desc: Option<&str>,
    ) -> Result<()> {
        let conn = self.inner.clone();
        let id = id.to_string();
        let desc = desc.map(|s| s.to_string());
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            conn.execute(
                "UPDATE segment SET user_description = ?1, origin = 'user' WHERE id = ?2",
                params![desc, id],
            )?;
            Ok(())
        })
        .await?
    }

    /// Drop every `origin='auto' AND status='active'` segment whose
    /// `start_ts >= from_ts`. Used by the segmenter on rerun to clear stale
    /// auto segments that are about to be regenerated; user-edited segments
    /// (origin='user') are untouched, and suspended history is preserved.
    pub async fn delete_auto_segments_from(&self, from_ts: i64) -> Result<usize> {
        let conn = self.inner.clone();
        task::spawn_blocking(move || -> Result<usize> {
            let conn = conn.blocking_lock();
            let n = conn.execute(
                "DELETE FROM segment
                 WHERE origin = 'auto' AND status = 'active' AND start_ts >= ?1",
                params![from_ts],
            )?;
            Ok(n)
        })
        .await?
    }

    /// Apply an edit atomically: mark `suspend_ids` as suspended and insert
    /// each row in `new_segs`. Also marks any report that references a
    /// suspended segment as stale.
    pub async fn replace_segments(
        &self,
        suspend_ids: &[String],
        new_segs: &[SegmentRow],
    ) -> Result<()> {
        let conn = self.inner.clone();
        let suspend_ids: Vec<String> = suspend_ids.to_vec();
        let new_segs: Vec<SegmentRow> = new_segs.to_vec();
        task::spawn_blocking(move || -> Result<()> {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction()?;
            {
                let mut stmt =
                    tx.prepare("UPDATE segment SET status = 'suspended' WHERE id = ?1")?;
                for id in &suspend_ids {
                    stmt.execute(params![id])?;
                }
            }
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO segment
                       (id, start_ts, end_ts, origin, replaces_json, hint, status, created_at, user_description)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )?;
                for seg in &new_segs {
                    let replaces_json = if seg.replaces.is_empty() {
                        None
                    } else {
                        Some(serde_json::to_string(&seg.replaces)?)
                    };
                    stmt.execute(params![
                        seg.id,
                        seg.start_ts,
                        seg.end_ts,
                        seg.origin.as_str(),
                        replaces_json,
                        seg.hint,
                        seg.status.as_str(),
                        seg.created_at,
                        seg.user_description,
                    ])?;
                }
            }
            // Stale propagation. Done inside the same transaction so an edit
            // that touches segments and the reports referencing them is
            // either fully visible or fully not.
            if !suspend_ids.is_empty() {
                let mut stmt = tx.prepare(
                    "UPDATE report SET stale = 1
                     WHERE stale = 0
                       AND EXISTS (
                         SELECT 1 FROM json_each(report.segment_ids_json)
                         WHERE json_each.value = ?1
                       )",
                )?;
                for id in &suspend_ids {
                    stmt.execute(params![id])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    // ---- reports ----

    pub async fn list_reports(&self, include_stale: bool) -> Result<Vec<ReportRow>> {
        let conn = self.inner.clone();
        task::spawn_blocking(move || -> Result<Vec<ReportRow>> {
            let conn = conn.blocking_lock();
            let mut stmt = conn.prepare(
                "SELECT id, created_at, range_start, range_end, segment_ids_json, body_md, stale
                 FROM report
                 WHERE (?1 = 1 OR stale = 0)
                 ORDER BY created_at DESC",
            )?;
            let include = if include_stale { 1i64 } else { 0i64 };
            let rows = stmt.query_map(params![include], row_to_report)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r??);
            }
            Ok(out)
        })
        .await?
    }

    pub async fn get_report(&self, id: &str) -> Result<Option<ReportRow>> {
        let conn = self.inner.clone();
        let id = id.to_string();
        task::spawn_blocking(move || -> Result<Option<ReportRow>> {
            let conn = conn.blocking_lock();
            let row = conn
                .query_row(
                    "SELECT id, created_at, range_start, range_end, segment_ids_json, body_md, stale
                     FROM report WHERE id = ?1",
                    params![id],
                    row_to_report,
                )
                .optional()?;
            match row {
                Some(r) => Ok(Some(r?)),
                None => Ok(None),
            }
        })
        .await?
    }

    pub async fn save_report(&self, report: &ReportRow) -> Result<()> {
        let conn = self.inner.clone();
        let report = report.clone();
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            let segs = serde_json::to_string(&report.segment_ids)?;
            let stale = if report.stale { 1i64 } else { 0i64 };
            conn.execute(
                "INSERT INTO report
                   (id, created_at, range_start, range_end, segment_ids_json, body_md, stale)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                     created_at = excluded.created_at,
                     range_start = excluded.range_start,
                     range_end = excluded.range_end,
                     segment_ids_json = excluded.segment_ids_json,
                     body_md = excluded.body_md,
                     stale = excluded.stale",
                params![
                    report.id,
                    report.created_at,
                    report.range_start,
                    report.range_end,
                    segs,
                    report.body_md,
                    stale,
                ],
            )?;
            Ok(())
        })
        .await?
    }
}

fn row_to_segment(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<SegmentRow>> {
    let id: String = r.get(0)?;
    let start_ts: i64 = r.get(1)?;
    let end_ts: Option<i64> = r.get(2)?;
    let origin: String = r.get(3)?;
    let replaces_json: Option<String> = r.get(4)?;
    let hint: Option<String> = r.get(5)?;
    let status: String = r.get(6)?;
    let created_at: i64 = r.get(7)?;
    let user_description: Option<String> = r.get(8)?;
    Ok((|| -> Result<SegmentRow> {
        let replaces: Vec<String> = match replaces_json.as_deref() {
            Some(s) if !s.is_empty() => serde_json::from_str(s)?,
            _ => Vec::new(),
        };
        Ok(SegmentRow {
            id,
            start_ts,
            end_ts,
            origin: SegmentOrigin::parse(&origin)?,
            replaces,
            hint,
            status: SegmentStatus::parse(&status)?,
            created_at,
            user_description,
        })
    })())
}

fn row_to_report(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ReportRow>> {
    let id: String = r.get(0)?;
    let created_at: i64 = r.get(1)?;
    let range_start: i64 = r.get(2)?;
    let range_end: i64 = r.get(3)?;
    let segs: String = r.get(4)?;
    let body_md: Option<String> = r.get(5)?;
    let stale: i64 = r.get(6)?;
    Ok((|| -> Result<ReportRow> {
        let segment_ids: Vec<String> = serde_json::from_str(&segs)?;
        Ok(ReportRow {
            id,
            created_at,
            range_start,
            range_end,
            segment_ids,
            body_md,
            stale: stale != 0,
        })
    })())
}

fn millis_to_utc(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_else(Utc::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(id: &str, start: i64, end: Option<i64>, origin: SegmentOrigin) -> SegmentRow {
        SegmentRow {
            id: id.into(),
            start_ts: start,
            end_ts: end,
            origin,
            replaces: vec![],
            hint: None,
            status: SegmentStatus::Active,
            created_at: 0,
            user_description: None,
        }
    }

    #[tokio::test]
    async fn cursor_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("p.sqlite")).await.unwrap();
        assert!(store.get_cursor().await.unwrap().is_none());
        let c = FsCursor {
            last_event_id: "abc".into(),
            last_occurred_at: Utc.timestamp_opt(123_456, 0).unwrap(),
        };
        store.set_cursor(&c).await.unwrap();
        let back = store.get_cursor().await.unwrap().unwrap();
        assert_eq!(back.last_event_id, "abc");
        assert_eq!(back.last_occurred_at.timestamp_millis(), 123_456_000);
    }

    #[tokio::test]
    async fn list_segments_filters_and_suspended() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("p.sqlite")).await.unwrap();
        for s in [
            seg("a", 100, Some(200), SegmentOrigin::Auto),
            seg("b", 300, Some(400), SegmentOrigin::Auto),
            seg("c", 500, None, SegmentOrigin::User),
        ] {
            store.insert_segment(&s).await.unwrap();
        }
        let all = store
            .list_segments(SegmentFilter::default())
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
        // Suspend `a`, default filter should hide it.
        store
            .replace_segments(&vec!["a".into()], &[])
            .await
            .unwrap();
        let active = store
            .list_segments(SegmentFilter::default())
            .await
            .unwrap();
        assert_eq!(active.len(), 2);
        let with_susp = store
            .list_segments(SegmentFilter {
                include_suspended: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(with_susp.len(), 3);
    }

    #[tokio::test]
    async fn replace_marks_reports_stale() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("p.sqlite")).await.unwrap();
        store
            .insert_segment(&seg("s1", 100, Some(200), SegmentOrigin::Auto))
            .await
            .unwrap();
        store
            .save_report(&ReportRow {
                id: "r1".into(),
                created_at: 1,
                range_start: 0,
                range_end: 1000,
                segment_ids: vec!["s1".into()],
                body_md: None,
                stale: false,
            })
            .await
            .unwrap();
        store
            .replace_segments(
                &vec!["s1".into()],
                &[seg("s1new", 100, Some(200), SegmentOrigin::User)],
            )
            .await
            .unwrap();
        let r = store.get_report("r1").await.unwrap().unwrap();
        assert!(r.stale, "report should be stale after referenced segment suspend");
    }

    #[tokio::test]
    async fn delete_auto_segments_keeps_user() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("p.sqlite")).await.unwrap();
        store
            .insert_segment(&seg("a", 100, Some(200), SegmentOrigin::Auto))
            .await
            .unwrap();
        store
            .insert_segment(&seg("u", 100, Some(200), SegmentOrigin::User))
            .await
            .unwrap();
        let n = store.delete_auto_segments_from(0).await.unwrap();
        assert_eq!(n, 1);
        let left = store
            .list_segments(SegmentFilter::default())
            .await
            .unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, "u");
    }

    #[tokio::test]
    async fn user_description_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("p.sqlite")).await.unwrap();
        store
            .insert_segment(&seg("a", 100, Some(200), SegmentOrigin::Auto))
            .await
            .unwrap();
        // Initially None, origin Auto.
        let row = store.get_segment("a").await.unwrap().unwrap();
        assert_eq!(row.user_description, None);
        assert_eq!(row.origin, SegmentOrigin::Auto);
        // Set to Some — also promotes origin to User so the description
        // survives the next segmenter rerun.
        store
            .update_segment_user_description("a", Some("kicking the tires"))
            .await
            .unwrap();
        let row = store.get_segment("a").await.unwrap().unwrap();
        assert_eq!(row.user_description.as_deref(), Some("kicking the tires"));
        assert_eq!(row.origin, SegmentOrigin::User);
        // Clear back to None — origin stays User on purpose; once the
        // user has taken a position on this range we keep it.
        store
            .update_segment_user_description("a", None)
            .await
            .unwrap();
        let row = store.get_segment("a").await.unwrap().unwrap();
        assert_eq!(row.user_description, None);
        assert_eq!(row.origin, SegmentOrigin::User);
    }

    #[tokio::test]
    async fn user_description_survives_auto_purge() {
        // Regression: PATCH user_description on an auto segment used to
        // leave it as origin='auto', so the very next segmenter rerun
        // (which calls delete_auto_segments_from(0)) would silently
        // throw away the note.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("p.sqlite")).await.unwrap();
        store
            .insert_segment(&seg("a", 100, Some(200), SegmentOrigin::Auto))
            .await
            .unwrap();
        store
            .update_segment_user_description("a", Some("the note"))
            .await
            .unwrap();
        // Segmenter rerun simulation.
        let deleted = store.delete_auto_segments_from(0).await.unwrap();
        assert_eq!(deleted, 0, "described segment must not be purged");
        let row = store.get_segment("a").await.unwrap().unwrap();
        assert_eq!(row.user_description.as_deref(), Some("the note"));
    }
}
